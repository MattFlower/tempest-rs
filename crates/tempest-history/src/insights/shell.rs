//! Whether a shell command an agent ran opens a pull request, rather than only
//! naming the command that does: in a search, a message or a file it writes.

use std::iter::Peekable;
use std::str::Chars;

/// Deepest nesting looked into; transcripts are not trusted.
const MAX_DEPTH: usize = 16;
/// Commands that only print or look for the words they are given.
const TEXT_ONLY: [&str; 9] = ["echo", "printf", "grep", "egrep", "fgrep", "rg", "ag", "git", "man"];

/// Whether `gh pr create` is among the commands `script` runs.
pub(super) fn creates_pr(script: &str) -> bool {
    runs(script, 0)
}

fn runs(script: &str, depth: usize) -> bool {
    let mut scan = Scan { chars: script.chars().peekable(), found: false };
    scan.commands(None, depth);
    scan.found
}

struct Scan<'a> {
    chars: Peekable<Chars<'a>>,
    found: bool,
}

impl Scan<'_> {
    /// Read commands up to `end`, or all there are.
    fn commands(&mut self, end: Option<char>, depth: usize) {
        if depth > MAX_DEPTH {
            // Nothing after it can be told apart any more.
            self.chars.by_ref().for_each(drop);
            return;
        }
        let mut words: Vec<String> = Vec::new();
        let mut word: Option<String> = None;
        // The next word is where a redirection goes.
        let mut redirected = false;
        // A shell on this line reads its script from the lines that follow.
        let mut is_script = false;
        let mut heredocs: Vec<(String, bool)> = Vec::new();
        while let Some(c) = self.chars.next() {
            if Some(c) == end {
                break;
            }
            match c {
                ' ' | '\t' | '\r' => {
                    if let Some(word) = word.take()
                        && !std::mem::take(&mut redirected)
                    {
                        words.push(word);
                    }
                }
                '#' if word.is_none() => while self.chars.next_if(|c| *c != '\n').is_some() {},
                '&' if self.chars.peek() == Some(&'>') => {}
                '\n' | ';' | '&' | '|' | '(' | ')' | '`' => {
                    words.extend(word.take().filter(|_| !redirected));
                    redirected = false;
                    self.found |= opens(&words, depth);
                    is_script |= reads_script(&words);
                    words.clear();
                    match c {
                        '\n' => {
                            for (end, tabs) in heredocs.drain(..) {
                                let lines = self.lines_to(&end, tabs);
                                self.found |= is_script && runs(&lines, depth + 1);
                            }
                            is_script = false;
                        }
                        '(' => self.commands(Some(')'), depth + 1),
                        '`' => self.commands(Some('`'), depth + 1),
                        _ => {}
                    }
                }
                '<' | '>' => {
                    // The number of what is redirected is no word of the command.
                    if let Some(word) = word.take()
                        && !std::mem::take(&mut redirected)
                        && !word.chars().all(|c| c.is_ascii_digit())
                    {
                        words.push(word);
                    }
                    if c == '<' && self.chars.next_if_eq(&'<').is_some() {
                        // `<<<` is followed by a word, not by lines.
                        if self.chars.next_if_eq(&'<').is_none() {
                            let tabs = self.chars.next_if_eq(&'-').is_some();
                            heredocs.push((self.delimiter(), tabs));
                            continue;
                        }
                    } else {
                        self.chars.next_if(|c| matches!(c, '>' | '&' | '|'));
                    }
                    redirected = true;
                }
                '\\' => match self.chars.next() {
                    Some('\n') | None => {}
                    Some(c) => word.get_or_insert_default().push(c),
                },
                '\'' => {
                    let quoted = self.chars.by_ref().take_while(|c| *c != '\'');
                    word.get_or_insert_default().extend(quoted);
                }
                '"' => self.double_quoted(word.get_or_insert_default(), depth),
                '$' if self.chars.next_if_eq(&'(').is_some() => {
                    word.get_or_insert_default().push('$');
                    self.commands(Some(')'), depth + 1);
                }
                c => word.get_or_insert_default().push(c),
            }
        }
        words.extend(word.filter(|_| !redirected));
        self.found |= opens(&words, depth);
    }

    fn double_quoted(&mut self, word: &mut String, depth: usize) {
        while let Some(c) = self.chars.next() {
            match c {
                '"' => return,
                '\\' => match self.chars.next() {
                    Some('\n') | None => {}
                    Some(c) => {
                        if !matches!(c, '"' | '\\' | '$' | '`') {
                            word.push('\\');
                        }
                        word.push(c);
                    }
                },
                '`' => self.commands(Some('`'), depth + 1),
                '$' if self.chars.next_if_eq(&'(').is_some() => {
                    word.push('$');
                    self.commands(Some(')'), depth + 1);
                }
                c => word.push(c),
            }
        }
    }

    /// The word that ends a here-document, without its quotes.
    fn delimiter(&mut self) -> String {
        while self.chars.next_if(|c| matches!(c, ' ' | '\t')).is_some() {}
        let mut word = String::new();
        let mut quote = None;
        let ends = |c: &char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '<' | '>' | ')');
        while let Some(c) = self.chars.next_if(|c| quote.is_some() || !ends(c)) {
            match c {
                c if quote == Some(c) => quote = None,
                '\'' | '"' if quote.is_none() => quote = Some(c),
                '\\' if quote.is_none() => word.extend(self.chars.next()),
                c => word.push(c),
            }
        }
        word
    }

    /// The lines of a here-document.
    fn lines_to(&mut self, end: &str, tabs: bool) -> String {
        let mut lines = String::new();
        while self.chars.peek().is_some() {
            let line: String = self.chars.by_ref().take_while(|c| *c != '\n').collect();
            let line = if tabs { line.trim_start_matches('\t') } else { &line };
            if line == end {
                break;
            }
            lines.push_str(line);
            lines.push('\n');
        }
        lines
    }
}

fn name(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// What follows the name of a shell among a command's words.
fn after_shell(words: &[String]) -> Option<&[String]> {
    let is_shell = |word: &String| matches!(name(word), "sh" | "bash" | "zsh" | "dash");
    words.iter().position(is_shell).map(|at| &words[at + 1..])
}

fn has_script_option(word: &str) -> bool {
    word.starts_with('-') && !word.starts_with("--") && word.ends_with('c')
}

/// Whether a command is a shell that is given its script as input.
fn reads_script(words: &[String]) -> bool {
    after_shell(words).is_some_and(|args| {
        let is_option = |arg: &String| arg.starts_with('-') && !has_script_option(arg);
        args.iter().any(|arg| arg == "-s") || args.iter().all(is_option)
    })
}

/// Whether one command, as its words, opens a pull request. What it is started
/// with (`env -u X`, `timeout 60`, `if`) is not looked at: words that were
/// quoted together are one, so that apart they are seldom just named.
fn opens(words: &[String], depth: usize) -> bool {
    let at = words
        .windows(3)
        .position(|words| name(&words[0]) == "gh" && words[1] == "pr" && words[2] == "create");
    if let Some(at) = at {
        return !words[..at].iter().any(|word| TEXT_ONLY.contains(&name(word)));
    }
    let script = after_shell(words)
        .and_then(|args| args.iter().skip_while(|arg| !has_script_option(arg)).nth(1));
    depth < MAX_DEPTH && script.is_some_and(|script| runs(script, depth + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_that_opens_a_pull_request_is_told_from_one_that_names_it() {
        for script in [
            "gh pr create --fill",
            "cd /x && git push -u origin HEAD && gh pr create --title 'a (b)' --body \"it's\"",
            "git push\ngh  pr \\\n  create -f 2>&1 | tail -1",
            "bash -lc gh pr create -f",
            "/bin/zsh -lc 'cd /x; gh pr create -f'",
            "bash -c \"gh pr create --title \\\"x\\\"\"",
            "URL=$(gh pr create --fill); echo \"$URL\"",
            "echo \"opened $(gh pr create --fill)\"",
            "GH_TOKEN=x timeout 60 /opt/homebrew/bin/gh pr create",
            "if ! gh pr create -f; then exit 1; fi",
            "(cd x && gh pr create)",
            "cat > b.md <<'EOF'\nIt's (new)\nEOF\ngh pr create -F b.md",
            "git commit -m \"$(cat <<'EOF'\nDon't (\nEOF\n)\" && gh pr create -f",
            "gh pr create --body \"$(cat <<'EOF'\nsee `x` and \"y\"\nEOF\n)\"",
            "make >&2 & gh pr create # done",
            "gh pr create</dev/null --fill",
            "gh pr create>out --fill",
            "2>/dev/null gh pr create --fill",
            "</dev/null gh pr create --fill",
            "gh 2>&1 pr create &>log",
            "env -u GH_TOKEN gh pr create --fill",
            "sudo -u developer gh pr create --fill",
            "sudo -u developer bash -lc 'cd /x && gh pr create'",
            "sh <<'SH'\ngh pr create --fill\nSH",
            "cat <<SH | bash -s\ngh pr create --fill\nSH",
            "cat >body.md <<'END BODY'\nIt's\nEND BODY\ngh pr create --body-file body.md",
            "cat <<<\"it's\" && gh pr create",
        ] {
            assert!(creates_pr(script), "{script}");
        }
        for script in [
            "rg \"gh pr create\" docs",
            "bash -lc rg \"gh pr create\" docs",
            "bash -lc \"rg 'a; gh pr create' docs\"",
            "echo 'Use gh pr create; see https://github.com/demo/docs/pull/7'",
            "echo use gh pr create",
            "grep -rn 'x\ngh pr create' .",
            "cat > how.md <<EOF\ngh pr create --fill\nEOF",
            "cat <<-\"END\"\n\tgh pr create\n\tEND\ngh pr list",
            "git commit -m \"Say when to\n\ngh pr create\"",
            "gh pr list # gh pr create",
            "timeout 5 rg gh pr create",
            "bash build.sh <<EOF\ngh pr create\nEOF",
            "cat > gh pr create.md; sh <<EOF\necho 'gh pr create'\nEOF",
            "gh pr view 7; man gh-pr-create",
            "gh pr create-something",
            "",
        ] {
            assert!(!creates_pr(script), "{script}");
        }
        // Not run out of stack by what a transcript holds.
        assert!(!creates_pr(&"$(".repeat(100_000)));
        assert!(!creates_pr(&"bash -c ".repeat(100_000)));
    }
}
