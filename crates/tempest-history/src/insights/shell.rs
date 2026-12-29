//! Whether a shell command an agent ran opens a pull request, rather than only
//! naming the command that does: in a search, a message or a file it writes.

use std::iter::Peekable;
use std::str::Chars;

/// Deepest nesting looked into; transcripts are not trusted.
const MAX_DEPTH: usize = 16;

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
        let mut heredocs: Vec<(String, bool)> = Vec::new();
        while let Some(c) = self.chars.next() {
            if Some(c) == end {
                break;
            }
            match c {
                ' ' | '\t' | '\r' => words.extend(word.take()),
                '#' if word.is_none() => while self.chars.next_if(|c| *c != '\n').is_some() {},
                '&' if self.chars.peek() == Some(&'>')
                    || word.as_ref().is_some_and(|word| word.ends_with(['>', '<'])) =>
                {
                    word.get_or_insert_default().push(c);
                }
                '\n' | ';' | '&' | '|' | '(' | ')' | '`' => {
                    words.extend(word.take());
                    self.found |= opens(&std::mem::take(&mut words), depth);
                    match c {
                        '\n' => heredocs.drain(..).for_each(|(end, tabs)| self.skip(&end, tabs)),
                        '(' => self.commands(Some(')'), depth + 1),
                        '`' => self.commands(Some('`'), depth + 1),
                        _ => {}
                    }
                }
                '<' if self.chars.next_if_eq(&'<').is_some() => {
                    words.extend(word.take());
                    // `<<<` is followed by a word, not by lines.
                    if self.chars.next_if_eq(&'<').is_none() {
                        let tabs = self.chars.next_if_eq(&'-').is_some();
                        heredocs.push((self.delimiter(), tabs));
                    }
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
        words.extend(word);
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
        let ends = |c: &char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '<' | '>' | ')');
        while let Some(c) = self.chars.next_if(|c| !ends(c)) {
            if !matches!(c, '\'' | '"' | '\\') {
                word.push(c);
            }
        }
        word
    }

    /// Pass over the lines of a here-document.
    fn skip(&mut self, end: &str, tabs: bool) {
        while self.chars.peek().is_some() {
            let line: String = self.chars.by_ref().take_while(|c| *c != '\n').collect();
            if (if tabs { line.trim_start_matches('\t') } else { &line }) == end {
                return;
            }
        }
    }
}

/// Whether one command, as its words, opens a pull request.
fn opens(words: &[String], depth: usize) -> bool {
    let mut words = words;
    // `GH_TOKEN=x`, `if`, `timeout 60` and the like come before the command.
    let mut wrapped = false;
    while let [first, rest @ ..] = words {
        let is_assignment = first.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        let is_wrapper = matches!(
            first.as_str(),
            "env" | "sudo" | "command" | "exec" | "nohup" | "time" | "timeout" | "nice"
        );
        let is_keyword =
            matches!(first.as_str(), "if" | "then" | "elif" | "else" | "while" | "until" | "do")
                || matches!(first.as_str(), "!" | "{");
        let of_wrapper = wrapped && first.starts_with(|c: char| c == '-' || c.is_ascii_digit());
        if !(is_assignment || is_wrapper || is_keyword || of_wrapper) {
            break;
        }
        wrapped |= is_wrapper;
        words = rest;
    }
    let [program, args @ ..] = words else {
        return false;
    };
    match program.rsplit('/').next().unwrap_or(program) {
        "gh" => matches!(args, [pr, create, ..] if pr == "pr" && create == "create"),
        "sh" | "bash" | "zsh" | "dash" => {
            let is_script =
                |arg: &String| arg.starts_with('-') && !arg.starts_with("--") && arg.ends_with('c');
            let Some(at) = args.iter().position(is_script) else {
                return false;
            };
            // One word, or its own words when the transcript had a list.
            match &args[at + 1..] {
                _ if depth >= MAX_DEPTH => false,
                [script, ..] if script.contains(char::is_whitespace) => runs(script, depth + 1),
                script => opens(script, depth + 1),
            }
        }
        _ => false,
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
