//! Find in Files: searching a worktree's contents with ripgrep.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::Value;

use crate::config::PathResolver;
use crate::file_tree::DEFAULT_IGNORED_DIRS;

mod replace;

pub use replace::{
    CompiledQuery, FileReplaceTarget, FileSearchGroup, LinePreview, LineReplaceTarget,
    MAX_LINES_PER_FILE, MAX_MATCHES_PER_LINE, MAX_PREVIEW_LINE_BYTES, MAX_REPLACE_FILE_BYTES,
    MAX_TOTAL_OCCURRENCES, MatchRangePair, REPLACE_BACKUP_MAX_AGE_SECS, REPLACE_BACKUP_MAX_COUNT,
    ReplaceBackupFile, ReplaceBackupManifest, ReplaceOptions, ReplaceProgress, ReplaceSummary,
    ReplacedFile, SearchLine, SearchWithSnapshots, SkipReason, SkippedFile, SplitLine,
    TextEncoding, UndoSummary, apply_replace_in_memory, apply_replace_with_progress, decode_text,
    encode_text, list_replace_backups, prune_replace_backups, replace_backup_retention_rule,
    resolve_contained_path, search_with_snapshots, sha256_hex, split_lines_preserving_endings,
    undo_replace_batch,
};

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
    search_with_cancel(worktree, query, resolver, &AtomicBool::new(false))
}

/// Search a worktree, aborting and killing ripgrep promptly if `cancel` is set.
pub fn search_with_cancel(
    worktree: &Path,
    query: &Query,
    resolver: &PathResolver,
    cancel: &AtomicBool,
) -> SearchResult {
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
    // Request 51 lines per file so we can distinguish "exactly 50" from "> 50 (truncated)".
    // Pass --crlf so anchored regexes (e.g. `foo$`) match CRLF disk files like buffers.
    command.args(["--json", "--hidden", "--crlf", "--max-count", "51"]);
    if !query.is_regex {
        command.arg("-F");
    }
    if !query.case_sensitive {
        command.arg("-i");
    }
    for dir in DEFAULT_IGNORED_DIRS {
        command.args(["--glob", &format!("!{dir}")]);
    }
    command
        .arg("--")
        .arg(&query.text)
        .arg(worktree)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return SearchResult::failed(error.to_string()),
    };
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let hit_limit = std::sync::Arc::new(AtomicBool::new(false));
    let hit_limit_reader = hit_limit.clone();
    let stdout_thread = std::thread::spawn(move || {
        use std::io::{BufRead as _, BufReader};
        let mut out = String::new();
        let mut match_lines = 0usize;
        if let Some(pipe) = stdout_pipe.take() {
            let mut reader = BufReader::new(pipe);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if line.contains("\"type\":\"match\"") {
                            match_lines += 1;
                        }
                        out.push_str(&line);
                        if match_lines > MAX_RESULTS {
                            hit_limit_reader.store(true, Ordering::Relaxed);
                            break;
                        }
                    }
                }
            }
        }
        out
    });
    let stderr_thread = std::thread::spawn(move || {
        use std::io::Read as _;
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_thread.join();
            let _ = stderr_thread.join();
            return SearchResult::default();
        }
        if hit_limit.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_thread.join();
                let _ = stderr_thread.join();
                return SearchResult::failed(error.to_string());
            }
        }
    }
    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();
    let stderr = String::from_utf8_lossy(&stderr);
    if stderr.to_lowercase().contains("regex parse error") {
        let first = stderr.lines().find(|line| !line.trim().is_empty()).unwrap_or("Invalid regex");
        return SearchResult::failed(format!("Invalid regex: {}", first.trim()));
    }
    parse_matches(&stdout, MAX_RESULTS)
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
}
