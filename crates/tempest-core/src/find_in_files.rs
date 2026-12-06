//! Find in Files: searching a worktree's contents with ripgrep.

use std::io::BufRead;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Deserialize;
use serde::de::{self, Deserializer, SeqAccess, Visitor};

use crate::config::PathResolver;
use crate::file_tree::DEFAULT_IGNORED_DIRS;

mod replace;

pub use replace::{
    CompiledQuery, CroppedMatchWindow, FileReplaceTarget, FileSearchGroup, LinePreview,
    LineReplaceTarget, MAX_LINES_PER_FILE, MAX_MATCHES_PER_LINE, MAX_PREVIEW_LINE_BYTES,
    MAX_REPLACE_FILE_BYTES, MAX_STORED_LINE_BYTES, MAX_TOTAL_CAPTURE_BYTES,
    MAX_TOTAL_CAPTURE_SLOTS, MAX_TOTAL_OCCURRENCES, MatchRangePair, ParsedReplacement,
    REPLACE_BACKUP_MAX_AGE_SECS, REPLACE_BACKUP_MAX_COUNT, ReplaceBackupFile,
    ReplaceBackupManifest, ReplaceOptions, ReplaceProgress, ReplaceSummary, ReplacedFile,
    SearchLine, SearchWithSnapshots, SkipReason, SkippedFile, SplitLine, TextEncoding, UndoSummary,
    WindowMatch, apply_replace_in_memory, apply_replace_in_memory_bounded,
    apply_replace_with_progress, decode_text, encode_text, list_replace_backups,
    prune_replace_backups, replace_backup_retention_rule, resolve_contained_path,
    search_with_snapshots, sha256_hex, split_lines_preserving_endings, undo_replace_batch,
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

/// Maximum raw bytes buffered for one `rg --json` line before falling back to
/// streaming discard + header extraction (prevents OOM on multi-MiB minified lines).
const MAX_RG_JSON_LINE_BYTES: usize = 512 * 1024;

#[derive(Deserialize)]
struct RgEvent {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    data: Option<RgData>,
}

#[derive(Deserialize)]
struct RgData {
    #[serde(default)]
    path: Option<RgText>,
    #[serde(default)]
    line_number: Option<u64>,
    #[serde(default)]
    lines: Option<RgText>,
    #[serde(default, deserialize_with = "deserialize_bounded_submatches")]
    submatches: BoundedSubmatches,
}

#[derive(Deserialize)]
struct RgText {
    #[serde(default)]
    text: Option<String>,
}

#[derive(Default)]
struct BoundedSubmatches {
    items: Vec<(usize, usize)>,
    truncated: bool,
}

#[derive(Deserialize)]
struct RgSubmatch {
    start: Option<u64>,
    end: Option<u64>,
}

fn deserialize_bounded_submatches<'de, D>(deserializer: D) -> Result<BoundedSubmatches, D::Error>
where
    D: Deserializer<'de>,
{
    struct BoundedVisitor;
    impl<'de> Visitor<'de> for BoundedVisitor {
        type Value = BoundedSubmatches;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a sequence of ripgrep submatches")
        }
        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut items = Vec::new();
            let mut truncated = false;
            while let Some(sub) = seq.next_element::<RgSubmatch>()? {
                if items.len() >= MAX_MATCHES_PER_LINE {
                    truncated = true;
                    // Drain remaining elements without storing them.
                    while seq.next_element::<de::IgnoredAny>()?.is_some() {}
                    break;
                }
                if let (Some(s), Some(e)) = (sub.start, sub.end) {
                    items.push((s as usize, e as usize));
                }
            }
            Ok(BoundedSubmatches { items, truncated })
        }
    }
    deserializer.deserialize_seq(BoundedVisitor)
}

fn truncate_utf8_prefix(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

fn extract_json_string_after(haystack: &str, needle: &str) -> Option<String> {
    let idx = haystack.find(needle)? + needle.len();
    let rest = &haystack[idx..];
    // Parse a JSON string starting at the opening quote.
    let mut end = 1usize;
    let bytes = rest.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    while end < bytes.len() {
        match bytes[end] {
            b'\\' => end += 2,
            b'"' => {
                return serde_json::from_str::<String>(&rest[..=end]).ok();
            }
            _ => end += 1,
        }
    }
    None
}

fn extract_u64_after(haystack: &[u8], needle: &[u8]) -> Option<u64> {
    let pos = haystack.windows(needle.len()).position(|w| w == needle)?;
    let rest = &haystack[pos + needle.len()..];
    let digits_end = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    if digits_end == 0 {
        return None;
    }
    std::str::from_utf8(&rest[..digits_end]).ok()?.parse::<u64>().ok()
}

/// Read one newline-delimited line from `reader` into `buf` up to `max_bytes`.
/// If the line exceeds `max_bytes`, discards the remainder streamingly while
/// scanning for `"line_number":<N>` so huge minified JSON lines never OOM.
fn read_bounded_rg_line(
    reader: &mut impl BufRead,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<(usize, bool, Option<u64>)> {
    buf.clear();
    let mut total = 0usize;
    let mut overflowed = false;
    let mut scanned_line_number = None;
    let mut tail = Vec::new();
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            break;
        }
        let nl_pos = avail.iter().position(|&b| b == b'\n');
        let take = nl_pos.map_or(avail.len(), |i| i + 1);
        let chunk = &avail[..take];
        total += take;
        if !overflowed {
            if buf.len() + chunk.len() <= max_bytes {
                buf.extend_from_slice(chunk);
            } else {
                let room = max_bytes.saturating_sub(buf.len());
                buf.extend_from_slice(&chunk[..room]);
                overflowed = true;
                let spill = &chunk[room..];
                tail.extend_from_slice(spill);
                if scanned_line_number.is_none() {
                    scanned_line_number = extract_u64_after(&tail, b"\"line_number\":");
                }
                if tail.len() > 64 {
                    tail.drain(..tail.len() - 64);
                }
            }
        } else if scanned_line_number.is_none() {
            tail.extend_from_slice(chunk);
            scanned_line_number = extract_u64_after(&tail, b"\"line_number\":");
            if tail.len() > 64 {
                tail.drain(..tail.len() - 64);
            }
        }
        reader.consume(take);
        if nl_pos.is_some() {
            break;
        }
    }
    Ok((total, overflowed, scanned_line_number))
}

fn parse_matches_streaming(
    mut reader: impl BufRead,
    max_results: usize,
    hit_limit: Option<&AtomicBool>,
) -> SearchResult {
    let mut result = SearchResult::default();
    let mut total_occurrences = 0usize;
    let mut current_begin_path: Option<String> = None;
    let mut buf = Vec::new();
    while let Ok((n, overflowed, scanned_line_no)) =
        read_bounded_rg_line(&mut reader, &mut buf, MAX_RG_JSON_LINE_BYTES)
    {
        if n == 0 {
            break;
        }
        if overflowed {
            let prefix = String::from_utf8_lossy(&buf);
            if !prefix.contains("\"type\":\"match\"") {
                continue;
            }
            if result.matches.len() >= max_results || total_occurrences >= MAX_TOTAL_OCCURRENCES {
                result.truncated = true;
                if let Some(flag) = hit_limit {
                    flag.store(true, Ordering::Relaxed);
                    break;
                }
                continue;
            }
            let file_path = extract_json_string_after(&prefix, "\"path\":{\"text\":")
                .or_else(|| current_begin_path.clone());
            let Some(file_path) = file_path.filter(|p| !p.is_empty()) else { continue };
            let line_number = scanned_line_no
                .or_else(|| extract_u64_after(&buf, b"\"line_number\":"))
                .unwrap_or(1) as u32;
            let preview = extract_json_string_after(&prefix, "\"lines\":{\"text\":")
                .map(|s| {
                    truncate_utf8_prefix(s.trim_end_matches(['\r', '\n']), MAX_STORED_LINE_BYTES)
                })
                .unwrap_or_default();
            result.truncated = true;
            total_occurrences += 1;
            result.matches.push(Match {
                file_path,
                line_number,
                line_text: preview,
                submatches: Vec::new(),
            });
            continue;
        }
        let Ok(line_str) = std::str::from_utf8(&buf) else { continue };
        let trimmed = line_str.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(event) = serde_json::from_str::<RgEvent>(trimmed) else { continue };
        match event.kind.as_str() {
            "begin" => {
                current_begin_path =
                    event.data.and_then(|d| d.path).and_then(|p| p.text).filter(|p| !p.is_empty());
            }
            "match" => {
                let Some(data) = event.data else { continue };
                let (Some(file_path), Some(line_number), Some(text)) = (
                    data.path.and_then(|p| p.text).filter(|p| !p.is_empty()),
                    data.line_number,
                    data.lines.and_then(|l| l.text),
                ) else {
                    continue;
                };
                if result.matches.len() >= max_results || total_occurrences >= MAX_TOTAL_OCCURRENCES
                {
                    result.truncated = true;
                    if let Some(flag) = hit_limit {
                        flag.store(true, Ordering::Relaxed);
                        break;
                    }
                    continue;
                }
                let text = text.strip_suffix('\n').unwrap_or(&text);
                let text = text.strip_suffix('\r').unwrap_or(text);
                let remaining = MAX_TOTAL_OCCURRENCES.saturating_sub(total_occurrences);
                let mut submatches = data.submatches.items;
                if data.submatches.truncated || submatches.len() > remaining {
                    submatches.truncate(remaining);
                    result.truncated = true;
                }
                total_occurrences += submatches.len().max(1);
                result.matches.push(Match {
                    file_path,
                    line_number: line_number as u32,
                    line_text: truncate_utf8_prefix(text, MAX_STORED_LINE_BYTES),
                    submatches,
                });
            }
            _ => {}
        }
    }
    result
}

/// Read the matches out of `rg --json` output with bounded memory and occurrence caps.
pub fn parse_matches(output: &str, max_results: usize) -> SearchResult {
    parse_matches_streaming(std::io::Cursor::new(output.as_bytes()), max_results, None)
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
        use std::io::BufReader;
        match stdout_pipe.take() {
            Some(pipe) => {
                parse_matches_streaming(BufReader::new(pipe), MAX_RESULTS, Some(&hit_limit_reader))
            }
            None => SearchResult::default(),
        }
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
    let parsed = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();
    let stderr = String::from_utf8_lossy(&stderr);
    if stderr.to_lowercase().contains("regex parse error") {
        let first = stderr.lines().find(|line| !line.trim().is_empty()).unwrap_or("Invalid regex");
        return SearchResult::failed(format!("Invalid regex: {}", first.trim()));
    }
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rg_line(path: &str, line: u32, text: &str, subs: &[(usize, usize)]) -> String {
        let submatches: Vec<serde_json::Value> = subs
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
    fn dense_and_oversized_rg_json_lines_are_bounded_during_discovery() {
        // 1. Dense single line with 2,500 submatches is capped to MAX_MATCHES_PER_LINE during parsing.
        let subs: Vec<(usize, usize)> = (0..2_500).map(|i| (i * 2, i * 2 + 1)).collect();
        let dense = rg_line("/ws/dense.min.js", 7, &"a ".repeat(2_500), &subs);
        let parsed = parse_matches(&dense, 10);
        assert!(parsed.truncated);
        assert_eq!(parsed.matches.len(), 1);
        assert_eq!(parsed.matches[0].line_number, 7);
        assert_eq!(parsed.matches[0].submatches.len(), MAX_MATCHES_PER_LINE);
        assert!(parsed.matches[0].line_text.len() <= MAX_STORED_LINE_BYTES);

        // 2. Single JSON event larger than MAX_RG_JSON_LINE_BYTES (700 KiB line) is streamed
        //    without buffering the whole line and still extracts path + exact line_number.
        let huge_text = "x".repeat(700 * 1024);
        let huge_json = format!(
            "{{\"type\":\"match\",\"data\":{{\"path\":{{\"text\":\"/ws/huge.min.js\"}},\"lines\":{{\"text\":\"{huge_text}\\n\"}},\"line_number\":42,\"submatches\":[{{\"start\":0,\"end\":716800}}]}}}}\n"
        );
        let parsed_huge = parse_matches(&huge_json, 10);
        assert!(parsed_huge.truncated);
        assert_eq!(parsed_huge.matches.len(), 1);
        assert_eq!(parsed_huge.matches[0].file_path, "/ws/huge.min.js");
        assert_eq!(parsed_huge.matches[0].line_number, 42);
        assert!(parsed_huge.matches[0].line_text.len() <= MAX_STORED_LINE_BYTES);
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
