//! Find in Files: searching a worktree's contents with ripgrep.

use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::Value;

use crate::config::PathResolver;
use crate::file_tree::DEFAULT_IGNORED_DIRS;

/// How many matches a search returns before it is cut short.
pub const MAX_RESULTS: usize = 500;

/// One matching line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Match {
    pub file_path: String,
    /// Numbered from 1.
    pub line_number: u32,
    /// The line, without its line ending.
    pub line_text: String,
    /// Where on the line the query matched, as byte ranges.
    pub submatches: Vec<(usize, usize)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchResult {
    pub matches: Vec<Match>,
    /// There were more matches than were returned.
    pub truncated: bool,
    pub error: Option<String>,
}

impl SearchResult {
    fn failed(message: impl Into<String>) -> SearchResult {
        SearchResult { error: Some(message.into()), ..Default::default() }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    pub text: String,
    /// The text is a regular expression rather than literal.
    pub is_regex: bool,
    pub case_sensitive: bool,
}

/// Read the matches out of `rg --json` output.
pub fn parse_matches(output: &str, max_results: usize) -> SearchResult {
    let mut result = SearchResult::default();
    for line in output.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if event["type"] != "match" {
            continue;
        }
        let data = &event["data"];
        let (Some(file_path), Some(line_number), Some(text)) = (
            data["path"]["text"].as_str().filter(|path| !path.is_empty()),
            data["line_number"].as_u64(),
            data["lines"]["text"].as_str(),
        ) else {
            continue;
        };
        if result.matches.len() >= max_results {
            result.truncated = true;
            continue;
        }
        let text = text.strip_suffix('\n').unwrap_or(text);
        let submatches = data["submatches"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|sub| {
                Some((sub["start"].as_u64()? as usize, sub["end"].as_u64()? as usize))
            })
            .collect();
        result.matches.push(Match {
            file_path: file_path.to_owned(),
            line_number: line_number as u32,
            line_text: text.strip_suffix('\r').unwrap_or(text).to_owned(),
            submatches,
        });
    }
    result
}

/// Search a worktree. Blocks until ripgrep is done; run it off the main thread.
pub fn search(worktree: &Path, query: &Query, resolver: &PathResolver) -> SearchResult {
    if query.text.trim().is_empty() {
        return SearchResult::default();
    }
    let Ok(rg) = resolver.resolve("rg", None) else {
        return SearchResult::failed("ripgrep not found in PATH");
    };
    if !worktree.is_dir() {
        return SearchResult::failed("Worktree path not found");
    }
    let mut command = Command::new(rg);
    // At most 50 matches from any one file, so one noisy file cannot crowd out the rest.
    command.args(["--json", "--hidden", "--max-count", "50"]);
    if !query.is_regex {
        command.arg("-F");
    }
    if !query.case_sensitive {
        command.arg("-i");
    }
    for dir in DEFAULT_IGNORED_DIRS {
        command.args(["--glob", &format!("!{dir}")]);
    }
    command.arg("--").arg(&query.text).arg(worktree).stdin(Stdio::null());
    let output = match command.output() {
        Ok(output) => output,
        Err(error) => return SearchResult::failed(error.to_string()),
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.to_lowercase().contains("regex parse error") {
        let first = stderr.lines().find(|line| !line.trim().is_empty()).unwrap_or("Invalid regex");
        return SearchResult::failed(format!("Invalid regex: {}", first.trim()));
    }
    parse_matches(&String::from_utf8_lossy(&output.stdout), MAX_RESULTS)
}

/// Lines of output kept from a search on a host: past [`MAX_RESULTS`]
/// matches however ripgrep spreads them over its JSON lines, and the
/// search there stops once they are read.
const HOST_OUTPUT_LINES: usize = 2000;

/// Matches kept from one file, so one noisy file cannot crowd out the rest.
const MAX_PER_FILE: usize = 50;

/// A POSIX `/bin/sh` script that searches the folder it runs in, on a host.
/// Its arguments are what [`host_search_args`] gives. It searches with
/// ripgrep if the host has it, else with `git grep` in a repository, else
/// with `grep -r`, and writes which on its first line, then that tool's
/// own output (see [`parse_host_search`]). Paths are relative to the folder.
pub fn host_search_script() -> String {
    let globs: String =
        DEFAULT_IGNORED_DIRS.iter().map(|dir| format!(" --glob '!{dir}'")).collect();
    let excludes: String =
        DEFAULT_IGNORED_DIRS.iter().map(|dir| format!(" --exclude-dir='{dir}'")).collect();
    let pathspecs: String =
        DEFAULT_IGNORED_DIRS.iter().map(|dir| format!(" ':(exclude,glob)**/{dir}/**'")).collect();
    format!(
        r#"mode=$1 case=$2 query=$3
if command -v rg >/dev/null 2>&1; then
  echo rg
  set -- --json --hidden --no-messages --max-count {per_file}{globs}
  [ "$mode" = literal ] && set -- "$@" -F
  [ "$case" = insensitive ] && set -- "$@" -i
  rg "$@" -e "$query" -- . | head -n {lines}
elif git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  echo git
  set -- -n -z -I --untracked --no-color
  if [ "$mode" = literal ]; then set -- "$@" -F; else set -- "$@" -E; fi
  [ "$case" = insensitive ] && set -- "$@" -i
  git -c grep.fullName=false -c grep.column=false -c grep.lineNumber=true \
    -c grep.patternType=basic -c grep.fallbackToNoIndex=false \
    grep "$@" -e "$query" -- .{pathspecs} | head -n {lines}
else
  echo grep
  set -- -r -n -I -s --null -m {per_file}{excludes}
  if [ "$mode" = literal ]; then set -- "$@" -F; else set -- "$@" -E; fi
  [ "$case" = insensitive ] && set -- "$@" -i
  grep "$@" -e "$query" . | head -n {lines}
fi
"#,
        lines = HOST_OUTPUT_LINES + 1,
        per_file = MAX_PER_FILE,
    )
}

/// The arguments [`host_search_script`] takes for a query.
pub fn host_search_args(query: &Query) -> [&str; 3] {
    [
        if query.is_regex { "regex" } else { "literal" },
        if query.case_sensitive { "sensitive" } else { "insensitive" },
        query.text.trim(),
    ]
}

/// Read what [`host_search_script`] wrote. Paths stay relative to the
/// folder searched; one that leaves it, or passes through a folder that is
/// never searched, is dropped before matches are counted.
pub fn parse_host_search(stdout: &[u8], stderr: &[u8], query: &Query) -> SearchResult {
    let stderr = String::from_utf8_lossy(stderr);
    let first_error =
        || stderr.lines().map(str::trim).find(|line| !line.is_empty()).map(str::to_owned);
    let (tool, output) = match stdout.iter().position(|&byte| byte == b'\n') {
        Some(end) => (&stdout[..end], &stdout[end + 1..]),
        None => {
            return SearchResult::failed(first_error().unwrap_or_else(|| "Search failed".into()));
        }
    };
    if tool == b"rg" && stderr.to_lowercase().contains("regex parse error") {
        return SearchResult::failed(format!(
            "Invalid regex: {}",
            first_error().unwrap_or_default()
        ));
    }
    let found = match tool {
        b"rg" => parse_matches(&String::from_utf8_lossy(output), usize::MAX).matches,
        b"git" | b"grep" => parse_grep_records(output, query),
        _ => return SearchResult::failed("Search failed"),
    };
    let mut result = SearchResult::default();
    let mut in_file = (String::new(), 0usize);
    for mut found in found {
        let Some(relative) = relative_below(&found.file_path) else {
            continue;
        };
        // At most 50 from one file, as ripgrep is asked; git grep cannot be.
        if in_file.0 != relative {
            in_file = (relative.clone(), 0);
        }
        in_file.1 += 1;
        if in_file.1 > MAX_PER_FILE {
            continue;
        }
        if result.matches.len() >= MAX_RESULTS {
            result.truncated = true;
            break;
        }
        found.file_path = relative;
        result.matches.push(found);
    }
    // `head` stopped the search: there may be more than was read.
    if output.iter().filter(|&&byte| byte == b'\n').count() >= HOST_OUTPUT_LINES {
        result.truncated = true;
    }
    if result.matches.is_empty()
        && let Some(line) = first_error()
    {
        let what = if query.is_regex { "Invalid regex" } else { "Search failed" };
        return SearchResult::failed(format!("{what}: {line}"));
    }
    result
}

/// `./src/a.rs` or `src/a.rs` as `src/a.rs`; none for a path that is
/// absolute, climbs out, or passes through a folder never searched.
fn relative_below(path: &str) -> Option<String> {
    let relative = path.strip_prefix("./").unwrap_or(path);
    let ok = !relative.is_empty()
        && !relative.starts_with('/')
        && relative.split('/').all(|part| part != ".." && !DEFAULT_IGNORED_DIRS.contains(&part));
    ok.then(|| relative.to_owned())
}

/// Read `grep --null -n` (`path\0line:text\n`) and `git grep -z -n`
/// (`path\0line\0text\n`) records. A name can hold a newline, so each
/// record is read name first, up to its NUL. Neither tool says where on
/// the line the query matched, so that is found again here. A record cut
/// short at the end is not read.
fn parse_grep_records(output: &[u8], query: &Query) -> Vec<Match> {
    let finder = Finder::new(query);
    let mut matches = Vec::new();
    let mut rest = output;
    while !rest.is_empty() {
        let Some(nul) = rest.iter().position(|&byte| byte == 0) else {
            break;
        };
        let Some(end) = rest[nul..].iter().position(|&byte| byte == b'\n').map(|at| nul + at)
        else {
            break;
        };
        let (path, record) = (&rest[..nul], &rest[nul + 1..end]);
        rest = &rest[end + 1..];
        let Ok(path) = std::str::from_utf8(path) else {
            continue;
        };
        let digits = record.iter().take_while(|byte| byte.is_ascii_digit()).count();
        let Some(line_number) =
            std::str::from_utf8(&record[..digits]).ok().and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if !matches!(record.get(digits), Some(b':' | 0)) {
            continue;
        }
        let text = String::from_utf8_lossy(&record[digits + 1..]);
        let text = text.strip_suffix('\r').unwrap_or(&text).to_owned();
        matches.push(Match {
            file_path: path.to_owned(),
            line_number,
            submatches: finder.find_all(&text),
            line_text: text,
        });
    }
    matches
}

/// Finds a query on a line, for output that does not say where it matched.
enum Finder {
    Literal { needle: String, case_sensitive: bool },
    Regex(regex::Regex),
    Nothing,
}

impl Finder {
    fn new(query: &Query) -> Finder {
        let text = query.text.trim();
        if text.is_empty() {
            return Finder::Nothing;
        }
        if !query.is_regex {
            return Finder::Literal {
                needle: text.to_owned(),
                case_sensitive: query.case_sensitive,
            };
        }
        // The host's grep understands extended regular expressions; what
        // reads the same here is highlighted, and the rest still listed.
        regex::RegexBuilder::new(text)
            .case_insensitive(!query.case_sensitive)
            .build()
            .map_or(Finder::Nothing, Finder::Regex)
    }

    fn find_all(&self, line: &str) -> Vec<(usize, usize)> {
        match self {
            Finder::Nothing => Vec::new(),
            Finder::Regex(regex) => regex
                .find_iter(line)
                .filter(|found| !found.is_empty())
                .map(|found| (found.start(), found.end()))
                .collect(),
            Finder::Literal { needle, case_sensitive } => {
                let (hay, needle) = (line.as_bytes(), needle.as_bytes());
                let same = |a: &[u8]| {
                    if *case_sensitive { a == needle } else { a.eq_ignore_ascii_case(needle) }
                };
                let mut found = Vec::new();
                let mut at = 0;
                while at + needle.len() <= hay.len() {
                    if same(&hay[at..at + needle.len()]) && line.is_char_boundary(at) {
                        found.push((at, at + needle.len()));
                        at += needle.len();
                    } else {
                        at += 1;
                    }
                }
                found
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rg_line(path: &str, line: u32, text: &str, subs: &[(usize, usize)]) -> String {
        let submatches: Vec<Value> = subs
            .iter()
            .map(|(start, end)| serde_json::json!({ "start": start, "end": end }))
            .collect();
        serde_json::json!({
            "type": "match",
            "data": { "path": { "text": path }, "line_number": line, "lines": { "text": text }, "submatches": submatches },
        })
        .to_string()
    }

    #[test]
    fn matches_are_read_from_ripgreps_json() {
        let output = [
            r#"{"type":"begin","data":{"path":{"text":"/ws/a.rs"}}}"#.to_owned(),
            rg_line("/ws/a.rs", 3, "let needle = 1;\n", &[(4, 10)]),
            rg_line("/ws/a.rs", 9, "needle + needle\r\n", &[(0, 6), (9, 15)]),
            "not json at all".to_owned(),
            r#"{"type":"match","data":{"path":{},"line_number":1,"lines":{"text":"x"}}}"#
                .to_owned(),
            r#"{"type":"end","data":{}}"#.to_owned(),
        ]
        .join("\n");
        let result = parse_matches(&output, 10);
        assert_eq!(result.error, None);
        assert!(!result.truncated);
        assert_eq!(
            result.matches,
            [
                Match {
                    file_path: "/ws/a.rs".into(),
                    line_number: 3,
                    line_text: "let needle = 1;".into(),
                    submatches: vec![(4, 10)]
                },
                Match {
                    file_path: "/ws/a.rs".into(),
                    line_number: 9,
                    line_text: "needle + needle".into(),
                    submatches: vec![(0, 6), (9, 15)]
                },
            ]
        );
        // More than the limit: the first are kept and the rest are counted as cut.
        let cut = parse_matches(&output, 1);
        assert_eq!((cut.matches.len(), cut.truncated), (1, true));
        assert_eq!(parse_matches("", 10), SearchResult::default());
    }

    #[test]
    fn a_worktree_is_searched_with_ripgrep() {
        let resolver = PathResolver::default();
        if resolver.resolve("rg", None).is_err() {
            eprintln!("skipped: ripgrep is not installed");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("src/a.rs", "fn main() {\n    let Needle = 1;\n}\n");
        write("src/b.txt", "no match here\nneedle (lower)\n");
        write(".hidden/c.txt", "needle in a hidden folder\n");
        write("node_modules/dep/d.js", "needle in a dependency\n");
        let run = |text: &str, is_regex: bool, case_sensitive: bool| {
            let query = Query { text: text.to_owned(), is_regex, case_sensitive };
            let mut result = search(dir.path(), &query, &resolver);
            result.matches.sort_by(|a, b| a.file_path.cmp(&b.file_path));
            result
        };
        let found = run("needle", false, false);
        let files: Vec<&str> =
            found.matches.iter().map(|m| m.file_path.rsplit('/').next().unwrap()).collect();
        assert_eq!(
            files,
            ["c.txt", "a.rs", "b.txt"],
            "hidden files are searched; dependencies are not"
        );
        let in_a = found.matches.iter().find(|m| m.file_path.ends_with("a.rs")).unwrap();
        assert_eq!(
            (in_a.line_number, in_a.line_text.as_str(), in_a.submatches.as_slice()),
            (2, "    let Needle = 1;", &[(8, 14)][..])
        );

        assert_eq!(run("needle", false, true).matches.len(), 2, "case matters when asked");
        assert_eq!(run("Ne+dle = \\d", true, true).matches.len(), 1);
        assert_eq!(run("a.b", false, false).matches.len(), 0, "a literal dot is not a wildcard");
        assert!(run("(unclosed", true, false).error.unwrap().starts_with("Invalid regex: "));
        assert_eq!(run("   ", false, false), SearchResult::default());
        let missing = search(
            &dir.path().join("gone"),
            &Query { text: "x".into(), ..Default::default() },
            &resolver,
        );
        assert_eq!(missing.error.as_deref(), Some("Worktree path not found"));
    }

    /// A folder of links to the tools named, to run the host script with
    /// only those on its PATH.
    fn tools(names: &[&str]) -> Option<tempfile::TempDir> {
        let resolver = PathResolver::default();
        let bin = tempfile::tempdir().unwrap();
        for name in names {
            let found = resolver.resolve(name, None).ok()?;
            std::os::unix::fs::symlink(found, bin.path().join(name)).unwrap();
        }
        Some(bin)
    }

    fn run_host_script(dir: &Path, bin: &Path, query: &Query) -> SearchResult {
        run_host_script_with(dir, bin, query).1
    }

    /// The tool the script chose, and what it found.
    fn run_host_script_with(dir: &Path, bin: &Path, query: &Query) -> (String, SearchResult) {
        let output = Command::new("/bin/sh")
            .arg("-c")
            .arg(host_search_script())
            .arg("_")
            .args(host_search_args(query))
            .current_dir(dir)
            .env_clear()
            .env("PATH", bin)
            .output()
            .unwrap();
        let mut result = parse_host_search(&output.stdout, &output.stderr, query);
        result.matches.sort_by(|a, b| a.file_path.cmp(&b.file_path));
        let tool = String::from_utf8_lossy(&output.stdout).lines().next().unwrap_or("").to_owned();
        (tool, result)
    }

    #[test]
    fn a_folder_on_a_host_is_searched_with_whatever_it_has() {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("src/a.rs", "fn main() {\n    let Needle = 1;\n}\n");
        write("src/b c.txt", "no match here\nneedle: needle (lower)\r\n");
        write(".hidden/c.txt", "needle in a hidden folder\n");
        write("node_modules/dep/d.js", "needle in a dependency\n");
        let git = |args: &[&str]| {
            let status =
                Command::new("git").args(args).current_dir(dir.path()).output().unwrap().status;
            assert!(status.success(), "git {args:?}");
        };
        let query = |text: &str, is_regex: bool, case_sensitive: bool| Query {
            text: text.to_owned(),
            is_regex,
            case_sensitive,
        };
        let check = |bin: &Path, tool: &str| {
            let (chosen, found) =
                run_host_script_with(dir.path(), bin, &query("needle", false, false));
            assert_eq!(chosen, tool);
            assert_eq!(found.error, None, "{tool}");
            let files: Vec<&str> = found.matches.iter().map(|m| m.file_path.as_str()).collect();
            assert_eq!(
                files,
                [".hidden/c.txt", "src/a.rs", "src/b c.txt"],
                "{tool}: relative paths, hidden files searched, dependencies not"
            );
            let in_a = &found.matches[1];
            assert_eq!(
                (in_a.line_number, in_a.line_text.as_str(), in_a.submatches.as_slice()),
                (2, "    let Needle = 1;", &[(8, 14)][..]),
                "{tool}"
            );
            let in_b = &found.matches[2];
            assert_eq!(
                (in_b.line_number, in_b.line_text.as_str(), in_b.submatches.as_slice()),
                (2, "needle: needle (lower)", &[(0, 6), (8, 14)][..]),
                "{tool}: a colon in the line and a CRLF ending"
            );
            let sensitive = run_host_script(dir.path(), bin, &query("needle", false, true));
            assert_eq!(sensitive.matches.len(), 2, "{tool}: case matters when asked");
            let regex = run_host_script(dir.path(), bin, &query("Ne+dle = [0-9]", true, true));
            assert_eq!(regex.matches.len(), 1, "{tool}");
            assert_eq!(regex.matches[0].submatches, [(8, 18)], "{tool}");
            let dot = run_host_script(dir.path(), bin, &query("a.b", false, false));
            assert_eq!(dot.matches.len(), 0, "{tool}: a literal dot is not a wildcard");
            let dash = run_host_script(dir.path(), bin, &query("-e", false, false));
            assert_eq!(dash.error, None, "{tool}: a query is never taken for an option");
            let bad = run_host_script(dir.path(), bin, &query("(unclosed", true, false));
            assert!(
                bad.error.as_deref().is_some_and(|error| error.starts_with("Invalid regex: ")),
                "{tool}: {bad:?}"
            );
        };

        // Without ripgrep or a repository: grep.
        let bin = tools(&["grep", "head"]).expect("grep and head");
        check(bin.path(), "grep");
        // With ripgrep.
        if let Some(bin) = tools(&["rg", "head"]) {
            check(bin.path(), "rg");
        } else {
            eprintln!("skipped ripgrep: it is not installed");
        }
        // In a repository without ripgrep: git grep, which also leaves
        // out what the repository ignores.
        let bin = tools(&["git", "grep", "head"]).expect("git");
        git(&["init", "-q"]);
        write(".gitignore", "*.log\n");
        write("debug.log", "needle in a log\n");
        // Whatever the user's own settings for git grep say.
        for (key, value) in [("grep.fullName", "true"), ("grep.column", "true")] {
            git(&["config", key, value]);
        }
        git(&["add", "-A"]);
        check(bin.path(), "git");
        // A folder below the top of the repository: paths are still its own.
        let (_, below) = run_host_script_with(
            &dir.path().join("src"),
            bin.path(),
            &query("let needle", false, false),
        );
        let found: Vec<(&str, u32)> =
            below.matches.iter().map(|m| (m.file_path.as_str(), m.line_number)).collect();
        assert_eq!(found, [("a.rs", 2)]);
    }

    #[test]
    fn a_host_searchs_output_is_checked() {
        let query = Query { text: "x".into(), ..Default::default() };
        // A path that leaves the folder, or one never searched, is dropped.
        let output = b"grep\n./ok.txt\x001:x\n../out.txt\x001:x\n/etc/passwd\x001:x\n.git/config\x001:x\n./cut.txt\x002:x";
        let result = parse_host_search(output, b"", &query);
        let files: Vec<&str> = result.matches.iter().map(|m| m.file_path.as_str()).collect();
        assert_eq!(files, ["ok.txt"], "and a line cut short is not read");
        // A newline in a name is part of the name, not the start of another.
        let output = b"git\nevil\nnotes.txt\x003\x00x marks\nplain.txt\x001\x00x\n";
        let result = parse_host_search(output, b"", &query);
        let found: Vec<(&str, u32, &str)> = result
            .matches
            .iter()
            .map(|m| (m.file_path.as_str(), m.line_number, m.line_text.as_str()))
            .collect();
        assert_eq!(found, [("evil\nnotes.txt", 3, "x marks"), ("plain.txt", 1, "x")]);
        // Dropped paths and a noisy file do not use up what is shown.
        let noisy: String = (1..=MAX_RESULTS).map(|n| format!("build/x\x00{n}:x\n")).collect();
        let busy: String = (1..=60).map(|n| format!("src/a\x00{n}:x\n")).collect();
        let result =
            parse_host_search(format!("grep\n{noisy}{busy}src/b\x001:x\n").as_bytes(), b"", &query);
        let in_a = result.matches.iter().filter(|m| m.file_path == "src/a").count();
        assert_eq!((in_a, result.matches.len(), result.truncated), (MAX_PER_FILE, 51, false));
        // Nothing came back but an error.
        let failed = parse_host_search(b"", b"sh: cannot run\n", &query);
        assert_eq!(failed.error.as_deref(), Some("sh: cannot run"));
        let many: String = (1..=MAX_RESULTS + 1).map(|n| format!("f{n}\x001:x\n")).collect();
        let cut = parse_host_search(format!("grep\n{many}").as_bytes(), b"", &query);
        assert_eq!((cut.matches.len(), cut.truncated), (MAX_RESULTS, true));
    }
}
