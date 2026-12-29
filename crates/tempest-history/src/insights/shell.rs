//! Whether a shell command an agent ran opens a pull request, rather than only
//! naming the command that does: in a search, a message or a file it writes.

use std::iter::Peekable;
use std::str::Chars;

/// Deepest nesting looked into; transcripts are not trusted.
const MAX_DEPTH: usize = 16;
/// Commands that only print or look for the words they are given.
const TEXT_ONLY: [&str; 9] = ["echo", "printf", "grep", "egrep", "fgrep", "rg", "ag", "git", "man"];

/// How many times `gh pr create` is among the commands `script` runs. None when
/// a command before it may have printed another pull request.
pub(super) fn creates_prs(script: &str) -> usize {
    runs(script, 0).certain()
}

/// The same of one command given as its words, which no shell reads.
pub(super) fn words_create_prs(words: &[String]) -> usize {
    opens(words, false, 0).certain()
}

/// What some commands do, in their order.
#[derive(Clone, Copy, Default)]
struct Found {
    creates: usize,
    /// One that tells of pull requests printed what it found.
    tells: bool,
    /// That was before one was opened.
    is_doubtful: bool,
}

impl Found {
    fn then(&mut self, next: Self) {
        self.is_doubtful |= next.is_doubtful || self.tells && next.creates > 0;
        self.creates += next.creates;
        self.tells |= next.tells;
    }

    fn certain(self) -> usize {
        if self.is_doubtful { 0 } else { self.creates }
    }
}

fn runs(script: &str, depth: usize) -> Found {
    let mut scan = Scan { chars: script.chars().peekable(), found: Found::default() };
    scan.commands(None, depth);
    scan.found
}

/// The lines that follow a command, as its input.
struct Heredoc {
    end: String,
    tabs: bool,
    is_quoted: bool,
    /// A shell further on in its pipeline, or its own, runs them.
    is_script: bool,
}

struct Scan<'a> {
    chars: Peekable<Chars<'a>>,
    found: Found,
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
        // Where what the command prints, or reads, is a file.
        let (mut is_quiet, mut has_input) = (false, false);
        let mut heredocs: Vec<Heredoc> = Vec::new();
        // The first of the pipeline being read.
        let mut pipeline = 0;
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
                '&' if self.chars.peek() == Some(&'>') => is_quiet = true,
                '\n' | ';' | '&' | '|' | '(' | ')' | '`' => {
                    words.extend(word.take().filter(|_| !redirected));
                    redirected = false;
                    self.found.then(opens(&words, is_quiet, depth));
                    if !has_input && reads_script(&words) {
                        heredocs[pipeline..].iter_mut().for_each(|lines| lines.is_script = true);
                    }
                    words.clear();
                    (is_quiet, has_input) = (false, false);
                    if c != '|' || self.chars.next_if_eq(&'|').is_some() {
                        pipeline = heredocs.len();
                    }
                    match c {
                        '\n' => {
                            for heredoc in heredocs.drain(..) {
                                let lines = self.lines_to(&heredoc);
                                if heredoc.is_script {
                                    self.found.then(runs(&lines, depth + 1));
                                } else if !heredoc.is_quoted {
                                    let chars = lines.chars().peekable();
                                    let mut scan = Scan { chars, found: Found::default() };
                                    scan.expanded(&mut String::new(), None, depth);
                                    self.found.then(scan.found);
                                }
                            }
                            pipeline = 0;
                        }
                        '(' => self.commands(Some(')'), depth + 1),
                        '`' => self.commands(Some('`'), depth + 1),
                        _ => {}
                    }
                }
                '<' | '>' => {
                    // The number of what is redirected is no word of the command.
                    let before = word.take().filter(|_| !std::mem::take(&mut redirected));
                    let (number, before): (Option<String>, _) = match before {
                        Some(word) if word.chars().all(|c| c.is_ascii_digit()) => {
                            (Some(word), None)
                        }
                        before => (None, before),
                    };
                    words.extend(before);
                    is_quiet |= c == '>' && number.is_none_or(|number| number == "1");
                    if c == '<' && self.chars.next_if_eq(&'<').is_some() {
                        // `<<<` is followed by a word, not by lines.
                        if self.chars.next_if_eq(&'<').is_none() {
                            let tabs = self.chars.next_if_eq(&'-').is_some();
                            let (end, is_quoted) = self.delimiter();
                            heredocs.push(Heredoc { end, tabs, is_quoted, is_script: false });
                            continue;
                        }
                    } else {
                        has_input |= c == '<';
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
                '"' => self.expanded(word.get_or_insert_default(), Some('"'), depth),
                '$' if self.chars.next_if_eq(&'(').is_some() => {
                    word.get_or_insert_default().push('$');
                    self.commands(Some(')'), depth + 1);
                }
                c => word.get_or_insert_default().push(c),
            }
        }
        words.extend(word.filter(|_| !redirected));
        self.found.then(opens(&words, is_quiet, depth));
    }

    /// Text up to `end` in which only substitutions are commands.
    fn expanded(&mut self, word: &mut String, end: Option<char>, depth: usize) {
        while let Some(c) = self.chars.next() {
            match c {
                c if Some(c) == end => return,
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

    /// The word that ends a here-document, without its quotes, and whether it
    /// had any.
    fn delimiter(&mut self) -> (String, bool) {
        while self.chars.next_if(|c| matches!(c, ' ' | '\t')).is_some() {}
        let mut word = String::new();
        let mut quote = None;
        let mut is_quoted = false;
        let ends = |c: &char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '<' | '>' | ')');
        while let Some(c) = self.chars.next_if(|c| quote.is_some() || !ends(c)) {
            is_quoted |= matches!(c, '\'' | '"' | '\\');
            match c {
                c if quote == Some(c) => quote = None,
                '\'' | '"' if quote.is_none() => quote = Some(c),
                '\\' if quote.is_none() => word.extend(self.chars.next()),
                c => word.push(c),
            }
        }
        (word, is_quoted)
    }

    /// The lines of a here-document.
    fn lines_to(&mut self, heredoc: &Heredoc) -> String {
        let mut lines = String::new();
        while self.chars.peek().is_some() {
            let line: String = self.chars.by_ref().take_while(|c| *c != '\n').collect();
            let line = if heredoc.tabs { line.trim_start_matches('\t') } else { &line };
            if line == heredoc.end {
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

fn is_text_only(words: &[String]) -> bool {
    words.iter().any(|word| TEXT_ONLY.contains(&name(word)))
}

/// What follows the name of a shell a command starts.
fn after_shell(words: &[String]) -> Option<&[String]> {
    let is_shell = |word: &String| matches!(name(word), "sh" | "bash" | "zsh" | "dash");
    let at = words.iter().position(is_shell)?;
    (!is_text_only(&words[..at])).then(|| &words[at + 1..])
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

/// What one command does, as its words. What it is started with (`env -u X`,
/// `timeout 60`, `if`) is not looked at: words that were quoted together are
/// one, so that apart they are seldom just named.
fn opens(words: &[String], is_quiet: bool, depth: usize) -> Found {
    let is_gh_pr = |words: &[String]| name(&words[0]) == "gh" && words[1] == "pr";
    if let Some(at) = words.windows(2).position(is_gh_pr) {
        let is_named = is_text_only(&words[..at]);
        let creates = !is_named && words.get(at + 2).is_some_and(|word| word == "create");
        let tells = !is_named && !creates && !is_quiet;
        return Found { creates: usize::from(creates), tells, is_doubtful: false };
    }
    let script = after_shell(words)
        .and_then(|args| args.iter().skip_while(|arg| !has_script_option(arg)).nth(1));
    match script {
        Some(script) if depth < MAX_DEPTH => {
            let mut found = runs(script, depth + 1);
            found.tells &= !is_quiet;
            found
        }
        _ => Found::default(),
    }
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
            "cat <<EOF\n$(gh pr create --fill)\nEOF",
            "gh pr view >/dev/null 2>&1 || gh pr create",
            "gh pr view &>/dev/null || (gh pr create)",
            "gh auth status && gh pr create && gh pr view",
        ] {
            assert_eq!(creates_prs(script), 1, "{script}");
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
            "echo bash -c 'gh pr create' https://github.com/acme/app/pull/7",
            "cat <<'DOC'; bash </dev/null\ngh pr create\nDOC",
            "cat <<'DOC'; sh -c ':'; sh\ngh pr create\nDOC",
            "cat <<'EOF'\n$(gh pr create --fill)\nEOF",
            // What was printed may be of one that was there already.
            "gh pr view --json url --jq .url || gh pr create --fill",
            "gh pr view 2>/dev/null || gh pr create --fill",
            "if ! gh pr list; then gh pr create; fi",
            "bash build.sh <<EOF\ngh pr create\nEOF",
            "cat > gh pr create.md; sh <<EOF\necho 'gh pr create'\nEOF",
            "gh pr view 7; man gh-pr-create",
            "gh pr create-something",
            "",
        ] {
            assert_eq!(creates_prs(script), 0, "{script}");
        }
        // Not run out of stack by what a transcript holds.
        assert_eq!(creates_prs(&"$(".repeat(100_000)), 0);
        assert_eq!(creates_prs(&"bash -c ".repeat(100_000)), 0);

        let words = |words: &[&str]| -> Vec<String> { words.iter().map(|w| (*w).into()).collect() };
        for (list, count) in [
            (&["bash", "-lc", "cd /x; gh pr create -f"][..], 1),
            (&["gh", "pr", "create"], 1),
            (&["rg", "example; gh pr create", "docs"], 0),
            (&["bash", "-lc", "rg 'a; gh pr create' docs"], 0),
        ] {
            assert_eq!(words_create_prs(&words(list)), count, "{list:?}");
        }
        assert_eq!(creates_prs("gh pr create -B main; gh pr create -B one"), 2);
    }
}
