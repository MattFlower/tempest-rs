//! Pure parser, data types, error classification, and formatting helpers for
//! `git blame --porcelain` annotations in the built-in editor.
//!
//! Kept free of `vcs` / `config` back-edges so it stays a leaf module; the
//! blocking subprocess runners live in `vcs::git_blame` / `vcs::git_commit_message`.

use std::collections::HashMap;
use std::sync::Arc;

use crate::time;

/// Cap `git blame --porcelain` stdout so a huge file cannot exhaust memory.
pub const MAX_BLAME_BYTES: u64 = 32 * 1024 * 1024;
/// Cap `git show --no-patch` commit message stdout.
pub const MAX_COMMIT_MESSAGE_BYTES: u64 = 256 * 1024;

/// Why `git blame` could not annotate a file, with a message fit to show the user.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BlameError {
    #[error("File is not in a Git repository.")]
    NotAGitRepo,
    #[error("File is not tracked by Git.")]
    Untracked,
    #[error("Git annotate output is too large to display.")]
    TooLarge,
    #[error("{0}")]
    Failed(String),
}

/// Metadata for one commit referenced by `git blame --porcelain`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlameCommit {
    /// Full hexadecimal commit hash (40 chars for SHA-1, 64 for SHA-256).
    /// All `'0'`s for uncommitted working-tree or in-memory buffer lines.
    pub hash: String,
    /// Abbreviated hash (first 8 characters).
    pub short_hash: String,
    pub author: String,
    pub author_mail: String,
    pub author_time: i64,
    pub author_tz: String,
    pub summary: String,
    pub is_uncommitted: bool,
    pub is_boundary: bool,
}

/// Annotation for a single line in the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlameLine {
    /// Index into [`BlameFile::commits`].
    pub commit: usize,
    /// 1-based line number in the originating commit.
    pub orig_line: usize,
    /// 1-based line number in the annotated buffer.
    pub final_line: usize,
    /// Path of the file in the originating commit (may differ after a rename),
    /// shared via `Arc<str>` across repeated lines in a commit to avoid
    /// per-line heap allocation amplification.
    pub filename: Arc<str>,
    /// Parent commit hash and path before this commit, when reported by Git.
    pub previous: Option<(Arc<str>, Arc<str>)>,
}

/// Parsed `git blame --porcelain` annotations for one file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlameFile {
    pub commits: Vec<BlameCommit>,
    /// 0-based by buffer row: `lines[row]` corresponds to 1-based line `row + 1`.
    pub lines: Vec<BlameLine>,
    /// Oldest and newest `author_time` across committed lines in this file.
    pub min_time: Option<i64>,
    pub max_time: Option<i64>,
}

impl BlameFile {
    /// Annotation and commit metadata for a 0-based buffer row.
    pub fn line_info(&self, row: usize) -> Option<(&BlameLine, &BlameCommit)> {
        let target = row + 1;
        let line = match self.lines.get(row) {
            Some(line) if line.final_line == target => line,
            _ => {
                let idx = self.lines.binary_search_by_key(&target, |l| l.final_line).ok()?;
                &self.lines[idx]
            }
        };
        let commit = self.commits.get(line.commit)?;
        Some((line, commit))
    }

    /// True when `row` starts a new contiguous block of lines from a commit.
    pub fn is_group_start(&self, row: usize) -> bool {
        let Some((current, _)) = self.line_info(row) else {
            return false;
        };
        row == 0 || self.line_info(row - 1).is_none_or(|(prev, _)| prev.commit != current.commit)
    }

    /// Normalized `[0.0, 1.0]` recency score for `commit` within this file
    /// (`0.0` = oldest, `1.0` = newest). Returns `None` for uncommitted lines.
    pub fn commit_heat(&self, commit: &BlameCommit) -> Option<f32> {
        if commit.is_uncommitted {
            return None;
        }
        let (min, max) = (self.min_time?, self.max_time?);
        Some(commit_heat_score(commit.author_time, min, max))
    }
}

/// Normalized `[0.0, 1.0]` recency score (`0.0` = oldest, `1.0` = newest).
pub fn commit_heat_score(author_time: i64, min_time: i64, max_time: i64) -> f32 {
    if max_time <= min_time {
        return 0.65;
    }
    let span = (max_time - min_time) as f64;
    let pos = (author_time.clamp(min_time, max_time) - min_time) as f64;
    (pos / span).clamp(0.0, 1.0) as f32
}

/// Format a Unix timestamp as `YYYY-MM-DD` in local time (falling back to UTC).
pub fn format_blame_date(unix_secs: i64) -> String {
    if let Some(local) = time::local_date(unix_secs) {
        return local;
    }
    if unix_secs >= 0 {
        let iso = time::iso8601((unix_secs as u64).saturating_mul(1000));
        if let Some(date) = iso.get(..10) {
            return date.to_owned();
        }
    }
    "unknown".to_owned()
}

/// Compact human-readable age relative to `now_secs` (e.g. `"3d ago"`).
pub fn format_relative_time(unix_secs: i64, now_secs: i64) -> String {
    let delta = now_secs.saturating_sub(unix_secs);
    if delta < 60 {
        return "just now".to_owned();
    }
    let minutes = delta / 60;
    if minutes < 60 {
        return format!("{minutes}m ago");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("{hours}h ago");
    }
    let days = hours / 24;
    if days < 30 {
        return format!("{days}d ago");
    }
    let months = days / 30;
    if months < 12 {
        return format!("{months}mo ago");
    }
    let years = days / 365;
    format!("{}y ago", years.max(1))
}

/// Truncate an author name cleanly on character boundaries to fit `max_chars`.
pub fn abbreviate_author(name: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let trimmed = name.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_owned();
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let mut out: String = trimmed.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

/// True only for exact Git full object IDs: 40 hex chars (SHA-1) or 64 hex chars (SHA-256).
pub fn is_full_blame_hash(token: &str) -> bool {
    (token.len() == 40 || token.len() == 64) && token.bytes().all(|b| b.is_ascii_hexdigit())
}

fn strip_angle_brackets(mail: &str) -> String {
    mail.trim().trim_start_matches('<').trim_end_matches('>').to_owned()
}

/// Decode a Git C-quoted pathname (e.g. `"caf\303\251.rs"` -> `café.rs`).
pub fn unquote_git_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'"' || bytes[bytes.len() - 1] != b'"' {
        return raw.to_owned();
    }
    let inner = &bytes[1..bytes.len() - 1];
    let mut out = Vec::with_capacity(inner.len());
    let mut i = 0;
    while i < inner.len() {
        if inner[i] == b'\\' && i + 1 < inner.len() {
            let next = inner[i + 1];
            match next {
                b'a' => {
                    out.push(0x07);
                    i += 2;
                }
                b'b' => {
                    out.push(0x08);
                    i += 2;
                }
                b'f' => {
                    out.push(0x0c);
                    i += 2;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                }
                b't' => {
                    out.push(b'\t');
                    i += 2;
                }
                b'v' => {
                    out.push(0x0b);
                    i += 2;
                }
                b'\\' | b'"' => {
                    out.push(next);
                    i += 2;
                }
                b'0'..=b'3'
                    if i + 3 < inner.len()
                        && (b'0'..=b'7').contains(&inner[i + 2])
                        && (b'0'..=b'7').contains(&inner[i + 3]) =>
                {
                    let val =
                        ((next - b'0') << 6) | ((inner[i + 2] - b'0') << 3) | (inner[i + 3] - b'0');
                    out.push(val);
                    i += 4;
                }
                _ => {
                    out.push(next);
                    i += 2;
                }
            }
        } else {
            out.push(inner[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// True if `line` has the shape of a `git blame --porcelain` record header
/// (`<full-hash> <orig-line> <final-line> [<num-lines>]`).
fn is_porcelain_header_line(line: &str) -> bool {
    let mut parts = line.split_whitespace();
    let (Some(hash), Some(orig), Some(final_l)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    is_full_blame_hash(hash) && orig.parse::<usize>().is_ok() && final_l.parse::<usize>().is_ok()
}

/// Parse raw `git blame --porcelain` stdout bytes into a [`BlameFile`].
pub fn parse_blame_porcelain(bytes: &[u8]) -> Result<BlameFile, BlameError> {
    if bytes.is_empty() {
        return Ok(BlameFile::default());
    }

    #[derive(Clone)]
    struct CommitPaths {
        filename: Arc<str>,
        previous: Option<(Arc<str>, Arc<str>)>,
    }

    let empty_path: Arc<str> = Arc::from("");
    let mut commits: Vec<BlameCommit> = Vec::new();
    // Remember each commit's most recent `(filename, previous)` using shared
    // `Arc<str>` handles so repeated lines in a `--porcelain` group inherit
    // path metadata in O(1) memory.
    let mut commit_paths: Vec<CommitPaths> = Vec::new();
    let mut commit_index: HashMap<String, usize> = HashMap::new();
    let mut entries: Vec<BlameLine> = Vec::new();

    struct Pending {
        hash: String,
        orig_line: usize,
        final_line: usize,
        author: Option<String>,
        author_mail: Option<String>,
        author_time: Option<i64>,
        author_tz: Option<String>,
        summary: Option<String>,
        is_boundary: bool,
        filename: Option<Arc<str>>,
        previous: Option<(Arc<str>, Arc<str>)>,
    }

    let mut current: Option<Pending> = None;

    for raw_line in bytes.split(|&b| b == b'\n') {
        if let Some(pending) = current.as_mut() {
            // A tab-prefixed line is the source line itself and ends this entry.
            if raw_line.starts_with(b"\t") {
                let pending = current.take().expect("checked as_mut");
                let idx = if let Some(&existing) = commit_index.get(&pending.hash) {
                    let commit = &mut commits[existing];
                    if let Some(author) = pending.author {
                        commit.author = author;
                    }
                    if let Some(mail) = pending.author_mail {
                        commit.author_mail = mail;
                    }
                    if let Some(ts) = pending.author_time {
                        commit.author_time = ts;
                    }
                    if let Some(tz) = pending.author_tz {
                        commit.author_tz = tz;
                    }
                    if let Some(summary) = pending.summary {
                        commit.summary = summary;
                    }
                    if pending.is_boundary {
                        commit.is_boundary = true;
                    }
                    existing
                } else {
                    let is_uncommitted = pending.hash.bytes().all(|b| b == b'0');
                    let short_hash: String = pending.hash.chars().take(8).collect();
                    let idx = commits.len();
                    commit_index.insert(pending.hash.clone(), idx);
                    commits.push(BlameCommit {
                        hash: pending.hash,
                        short_hash,
                        author: pending.author.unwrap_or_default(),
                        author_mail: pending.author_mail.unwrap_or_default(),
                        author_time: pending.author_time.unwrap_or(0),
                        author_tz: pending.author_tz.unwrap_or_default(),
                        summary: pending.summary.unwrap_or_default(),
                        is_uncommitted,
                        is_boundary: pending.is_boundary,
                    });
                    commit_paths
                        .push(CommitPaths { filename: Arc::clone(&empty_path), previous: None });
                    idx
                };
                if let Some(filename) = pending.filename {
                    commit_paths[idx].filename = filename;
                }
                if let Some(previous) = pending.previous {
                    commit_paths[idx].previous = Some(previous);
                }
                let CommitPaths { filename, previous } = commit_paths[idx].clone();
                entries.push(BlameLine {
                    commit: idx,
                    orig_line: pending.orig_line,
                    final_line: pending.final_line,
                    filename,
                    previous,
                });
                continue;
            }

            let trimmed = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            let text = String::from_utf8_lossy(trimmed);
            if text == "boundary" {
                pending.is_boundary = true;
            } else if let Some(rest) = text.strip_prefix("author ") {
                pending.author = Some(rest.to_owned());
            } else if let Some(rest) = text.strip_prefix("author-mail ") {
                pending.author_mail = Some(strip_angle_brackets(rest));
            } else if let Some(rest) = text.strip_prefix("author-time ") {
                if let Ok(ts) = rest.trim().parse::<i64>() {
                    pending.author_time = Some(ts);
                }
            } else if let Some(rest) = text.strip_prefix("author-tz ") {
                pending.author_tz = Some(rest.trim().to_owned());
            } else if let Some(rest) = text.strip_prefix("summary ") {
                pending.summary = Some(rest.to_owned());
            } else if let Some(rest) = text.strip_prefix("filename ") {
                pending.filename = Some(Arc::from(unquote_git_path(rest)));
            } else if let Some(rest) = text.strip_prefix("previous ")
                && let Some((prev_hash, prev_path)) = rest.split_once(' ')
                && is_full_blame_hash(prev_hash)
            {
                pending.previous =
                    Some((Arc::from(prev_hash), Arc::from(unquote_git_path(prev_path))));
            } else if is_porcelain_header_line(&text) {
                return Err(BlameError::Failed(
                    "Malformed git blame output: missing source line.".to_owned(),
                ));
            }
            continue;
        }

        let trimmed = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if trimmed.is_empty() {
            continue;
        }
        let Ok(header) = std::str::from_utf8(trimmed) else {
            return Err(BlameError::Failed("Unexpected non-UTF-8 git blame header.".to_owned()));
        };
        let mut parts = header.split_whitespace();
        let (Some(hash), Some(orig), Some(final_l)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(BlameError::Failed(format!("Malformed git blame header: {header}")));
        };
        if !is_full_blame_hash(hash) {
            return Err(BlameError::Failed(format!("Malformed git blame commit hash: {hash}")));
        }
        let (Ok(orig_line), Ok(final_line)) = (orig.parse::<usize>(), final_l.parse::<usize>())
        else {
            return Err(BlameError::Failed(format!("Malformed git blame line numbers: {header}")));
        };
        current = Some(Pending {
            hash: hash.to_owned(),
            orig_line,
            final_line,
            author: None,
            author_mail: None,
            author_time: None,
            author_tz: None,
            summary: None,
            is_boundary: false,
            filename: None,
            previous: None,
        });
    }

    if current.is_some() {
        return Err(BlameError::Failed("Unexpected end of git blame output.".to_owned()));
    }

    entries.sort_by_key(|line| line.final_line);
    let mut min_time: Option<i64> = None;
    let mut max_time: Option<i64> = None;
    for commit in &commits {
        if commit.is_uncommitted {
            continue;
        }
        min_time = Some(min_time.map_or(commit.author_time, |m| m.min(commit.author_time)));
        max_time = Some(max_time.map_or(commit.author_time, |m| m.max(commit.author_time)));
    }

    Ok(BlameFile { commits, lines: entries, min_time, max_time })
}

/// Interpret a non-zero `git blame` exit status and stderr into a clean [`BlameError`].
pub fn interpret_blame_error(code: i32, stderr: &str) -> BlameError {
    for raw_line in stderr.lines() {
        let lower = raw_line.trim().to_ascii_lowercase();
        if lower.starts_with("fatal: no such path ")
            || lower.starts_with("fatal: cannot stat path ")
            || lower.starts_with("fatal: bad revision 'head'")
            || lower.contains("exists on disk, but not in")
            || lower.contains("does not have any commits yet")
        {
            return BlameError::Untracked;
        }
        if lower.starts_with("fatal: not a git repository") {
            return BlameError::NotAGitRepo;
        }
    }
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        BlameError::Failed(format!("git blame failed (exit {code})."))
    } else {
        BlameError::Failed(crate::redact::without_secrets_in_output(stderr).trim().to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_porcelain_with_repeated_commits_preserving_filename_and_previous() {
        let sha1 = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
        let parent = "1111111111111111111111111111111111111111";
        let zeros = "0000000000000000000000000000000000000000";
        let raw = format!(
            "\
{sha1} 1 1 2
author Ada Lovelace
author-mail <ada@example.com>
author-time 1700000000
author-tz +0000
committer Ada Lovelace
committer-mail <ada@example.com>
committer-time 1700000000
committer-tz +0000
summary Initial algorithm
previous {parent} old_engine.rs
boundary
filename engine.rs
\tfn main() {{
{sha1} 2 2
\t    let x = 1;
{zeros} 3 3 1
author Not Committed Yet
author-mail <not.committed.yet>
author-time 1700003600
author-tz -0500
committer Not Committed Yet
committer-mail <not.committed.yet>
committer-time 1700003600
committer-tz -0500
summary Version of engine.rs from engine.rs
filename engine.rs
\t    println!(\"{{x}}\");
{sha1} 3 4 1
\t}}
"
        );
        let blame = parse_blame_porcelain(raw.as_bytes()).expect("parse porcelain");
        assert_eq!(blame.commits.len(), 2);
        assert_eq!(blame.lines.len(), 4);

        let (l0, c0) = blame.line_info(0).unwrap();
        assert_eq!(l0.orig_line, 1);
        assert_eq!(l0.final_line, 1);
        assert_eq!(&*l0.filename, "engine.rs");
        assert_eq!(l0.previous, Some((Arc::from(parent), Arc::from("old_engine.rs"))));
        assert_eq!(c0.short_hash, "a1b2c3d4");
        assert_eq!(c0.author, "Ada Lovelace");
        assert_eq!(c0.author_mail, "ada@example.com");
        assert_eq!(c0.summary, "Initial algorithm");
        assert!(c0.is_boundary);
        assert!(!c0.is_uncommitted);
        assert!(blame.is_group_start(0));
        assert!(!blame.is_group_start(1));

        // Continuation line inherits filename and previous via shared Arc<str>.
        let (l1, _) = blame.line_info(1).unwrap();
        assert_eq!(&*l1.filename, "engine.rs");
        assert!(Arc::ptr_eq(&l0.filename, &l1.filename));
        assert_eq!(l1.previous, Some((Arc::from(parent), Arc::from("old_engine.rs"))));

        let (_, c2) = blame.line_info(2).unwrap();
        assert!(c2.is_uncommitted);
        assert!(blame.is_group_start(2));
        assert!(blame.commit_heat(c2).is_none());

        let (l3, c3) = blame.line_info(3).unwrap();
        assert_eq!(c3.hash, sha1);
        assert_eq!(&*l3.filename, "engine.rs");
        assert!(blame.is_group_start(3));
        assert_eq!(blame.min_time, Some(1_700_000_000));
        assert_eq!(blame.max_time, Some(1_700_000_000));
    }

    #[test]
    fn parses_sha256_and_unquotes_git_filenames() {
        let sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let parent = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        let raw = format!(
            "\
{sha256} 5 1 1
author Grace Hopper
author-mail <grace@navy.mil>
author-time 1710000000
author-tz -0500
summary Rename module
previous {parent} \"old\\tdir/\\\"a\\\\b\\\".rs\"
filename \"caf\\303\\251.rs\"
\tpub fn run() {{}}
"
        );
        let blame = parse_blame_porcelain(raw.as_bytes()).expect("parse sha256");
        assert_eq!(blame.lines.len(), 1);
        let (line, commit) = blame.line_info(0).unwrap();
        assert_eq!(commit.hash, sha256);
        assert_eq!(commit.short_hash, "01234567");
        assert_eq!(&*line.filename, "café.rs");
        assert_eq!(line.previous, Some((Arc::from(parent), Arc::from("old\tdir/\"a\\b\".rs"))));
    }

    #[test]
    fn rejects_invalid_hash_lengths_truncated_and_missing_source_records() {
        let bad_41 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let raw_bad_hash = format!("{bad_41} 1 1 1\nauthor Alice\nfilename x.rs\n\tx\n");
        assert!(parse_blame_porcelain(raw_bad_hash.as_bytes()).is_err());

        let valid_40 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let raw_truncated = format!("{valid_40} 1 1 1\nauthor Alice\nfilename x.rs\n");
        assert!(parse_blame_porcelain(raw_truncated.as_bytes()).is_err());

        let sha_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let raw_missing_source = format!(
            "{valid_40} 1 1 1\nauthor Alice\n{sha_b} 2 2 1\nauthor Bob\nfilename f\n\tsecond\n"
        );
        assert!(parse_blame_porcelain(raw_missing_source.as_bytes()).is_err());
    }

    #[test]
    fn error_classifier_does_not_misclassify_filenames_containing_git_phrases() {
        assert_eq!(
            interpret_blame_error(128, "fatal: no such path 'not a git repository.txt' in HEAD\n"),
            BlameError::Untracked
        );
        assert_eq!(
            interpret_blame_error(
                128,
                "fatal: not a git repository (or any of the parent directories): .git\n"
            ),
            BlameError::NotAGitRepo
        );
        assert_eq!(
            interpret_blame_error(
                128,
                "fatal: no such path 'https://build:s3cret@forge.test/a.rs' in HEAD\n"
            ),
            BlameError::Untracked
        );
        let err = interpret_blame_error(
            128,
            "fatal: bad config line 2 in file /tmp/https://build:s3cret@forge.test/config?token=tok\n",
        );
        match err {
            BlameError::Failed(msg) => {
                assert!(!msg.contains("s3cret"), "{msg}");
                assert!(!msg.contains("token=tok"), "{msg}");
                assert!(msg.contains("https://…@forge.test/config?…"), "{msg}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn empty_input_produces_empty_blame() {
        let blame = parse_blame_porcelain(b"").expect("empty");
        assert!(blame.lines.is_empty());
        assert!(blame.commits.is_empty());
    }

    #[test]
    fn formatting_helpers_handle_utf8_and_ranges() {
        assert_eq!(abbreviate_author("Ada Lovelace", 20), "Ada Lovelace");
        assert_eq!(abbreviate_author("Ada Lovelace", 5), "Ada …");
        assert_eq!(abbreviate_author("Élodie", 4), "Élo…");
        assert_eq!(format_relative_time(1000, 1020), "just now");
        assert_eq!(format_relative_time(1000, 1000 + 5 * 60), "5m ago");
        assert_eq!(format_relative_time(1000, 1000 + 3 * 3600), "3h ago");
        assert_eq!(format_relative_time(1000, 1000 + 4 * 86400), "4d ago");
        assert_eq!(format_relative_time(1000, 1000 + 65 * 86400), "2mo ago");
        assert_eq!(format_relative_time(1000, 1000 + 800 * 86400), "2y ago");
        assert_eq!(commit_heat_score(100, 100, 200), 0.0);
        assert_eq!(commit_heat_score(200, 100, 200), 1.0);
        assert_eq!(commit_heat_score(150, 100, 200), 0.5);
    }
}
