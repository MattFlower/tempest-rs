//! Git annotate (`git blame --porcelain`) for the built-in editor.
//!
//! Every subprocess function here blocks; call them off the main thread.

use std::collections::HashMap;
use std::path::Path;

use super::{Tool, is_commit_id};
use crate::config::{AppConfig, PathResolver};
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
    /// Path of the file in the originating commit (may differ after a rename).
    pub filename: String,
    /// Parent commit hash and path before this commit, when reported by Git.
    pub previous: Option<(String, String)>,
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

fn is_full_blame_hash(token: &str) -> bool {
    (40..=64).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_hexdigit())
}

fn strip_angle_brackets(mail: &str) -> String {
    mail.trim().trim_start_matches('<').trim_end_matches('>').to_owned()
}

/// Parse raw `git blame --porcelain` stdout bytes into a [`BlameFile`].
pub fn parse_blame_porcelain(bytes: &[u8]) -> Result<BlameFile, BlameError> {
    if bytes.is_empty() {
        return Ok(BlameFile::default());
    }

    let mut commits: Vec<BlameCommit> = Vec::new();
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
        filename: Option<String>,
        previous: Option<(String, String)>,
    }

    let mut current: Option<Pending> = None;

    for raw_line in bytes.split(|&b| b == b'\n') {
        if let Some(pending) = current.as_mut() {
            // A tab-prefixed line is the source line itself and ends this entry.
            if raw_line.starts_with(b"\t") {
                let pending = current.take().expect("checked as_mut");
                let idx = if let Some(&existing) = commit_index.get(&pending.hash) {
                    // Fill in any fields if a later stanza supplies them.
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
                    idx
                };
                entries.push(BlameLine {
                    commit: idx,
                    orig_line: pending.orig_line,
                    final_line: pending.final_line,
                    filename: pending.filename.unwrap_or_default(),
                    previous: pending.previous,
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
                pending.filename = Some(rest.to_owned());
            } else if let Some(rest) = text.strip_prefix("previous ")
                && let Some((prev_hash, prev_path)) = rest.split_once(' ')
                && is_full_blame_hash(prev_hash)
            {
                pending.previous = Some((prev_hash.to_owned(), prev_path.to_owned()));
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
    let trimmed = stderr.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("not a git repository") {
        return BlameError::NotAGitRepo;
    }
    if lower.contains("no such path")
        || lower.contains("exists on disk, but not in")
        || lower.contains("cannot stat path")
        || lower.contains("bad revision 'head'")
        || lower.contains("does not have any commits yet")
    {
        return BlameError::Untracked;
    }
    if trimmed.is_empty() {
        BlameError::Failed(format!("git blame failed (exit {code})."))
    } else {
        BlameError::Failed(trimmed.to_owned())
    }
}

/// Run `git blame --porcelain` on a local file.
///
/// When `contents` is `Some`, passes those bytes via `--contents -` so unsaved
/// editor buffers and uncommitted edits annotate at their exact live line numbers.
pub fn git_blame(
    file: &Path,
    contents: Option<&[u8]>,
    config: &AppConfig,
    resolver: &PathResolver,
) -> Result<BlameFile, BlameError> {
    let dir = file.parent().ok_or(BlameError::NotAGitRepo)?;
    let name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| BlameError::Failed("Invalid file path.".to_owned()))?;
    // Colocated jj+git repos also carry `.git`, so check for `.git` directly.
    if !dir.ancestors().any(|ancestor| ancestor.join(".git").exists()) {
        return Err(BlameError::NotAGitRepo);
    }
    let git = Tool::new("git", config.git_path.clone(), resolver.clone());
    let target = format!("./{name}");
    let mut args = vec!["--literal-pathspecs", "blame", "--porcelain"];
    if contents.is_some() {
        args.extend(["--contents", "-"]);
    }
    args.extend(["--", &target]);
    let (code, stdout, stderr) = git
        .output_raw_bounded_with_stdin(&args, dir, contents, MAX_BLAME_BYTES)
        .map_err(|err| {
            if err.0.contains("too large") {
                BlameError::TooLarge
            } else {
                BlameError::Failed(err.0)
            }
        })?;
    if code != 0 {
        return Err(interpret_blame_error(code, &stderr));
    }
    parse_blame_porcelain(&stdout)
}

/// Fetch the full commit message (`%B`) for `hash` in the repository containing `file`.
pub fn git_commit_message(
    file: &Path,
    hash: &str,
    config: &AppConfig,
    resolver: &PathResolver,
) -> Result<String, BlameError> {
    if !is_commit_id(hash) || hash.bytes().all(|b| b == b'0') {
        return Err(BlameError::Failed("Invalid commit hash.".to_owned()));
    }
    let dir = file.parent().ok_or(BlameError::NotAGitRepo)?;
    if !dir.ancestors().any(|ancestor| ancestor.join(".git").exists()) {
        return Err(BlameError::NotAGitRepo);
    }
    let git = Tool::new("git", config.git_path.clone(), resolver.clone());
    let (code, stdout, stderr) = git
        .output_raw_bounded(
            &["--literal-pathspecs", "show", "--no-patch", "--format=%B", hash, "--"],
            dir,
            MAX_COMMIT_MESSAGE_BYTES,
        )
        .map_err(|err| BlameError::Failed(err.0))?;
    if code != 0 {
        let msg = stderr.trim();
        return Err(BlameError::Failed(if msg.is_empty() {
            format!("git show failed (exit {code}).")
        } else {
            msg.to_owned()
        }));
    }
    Ok(String::from_utf8_lossy(&stdout).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcs::test_support::{has, resolver};

    #[test]
    fn parses_porcelain_with_repeated_commits_and_uncommitted_lines() {
        let sha1 = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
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
filename engine.rs
\t}}
"
        );
        let blame = parse_blame_porcelain(raw.as_bytes()).expect("parse porcelain");
        assert_eq!(blame.commits.len(), 2);
        assert_eq!(blame.lines.len(), 4);

        let (l0, c0) = blame.line_info(0).unwrap();
        assert_eq!(l0.orig_line, 1);
        assert_eq!(l0.final_line, 1);
        assert_eq!(l0.filename, "engine.rs");
        assert_eq!(c0.short_hash, "a1b2c3d4");
        assert_eq!(c0.author, "Ada Lovelace");
        assert_eq!(c0.author_mail, "ada@example.com");
        assert_eq!(c0.summary, "Initial algorithm");
        assert!(c0.is_boundary);
        assert!(!c0.is_uncommitted);
        assert!(blame.is_group_start(0));
        assert!(!blame.is_group_start(1));

        let (_, c2) = blame.line_info(2).unwrap();
        assert!(c2.is_uncommitted);
        assert!(blame.is_group_start(2));
        assert!(blame.commit_heat(c2).is_none());

        let (_, c3) = blame.line_info(3).unwrap();
        assert_eq!(c3.hash, sha1);
        assert!(blame.is_group_start(3));
        assert_eq!(blame.min_time, Some(1_700_000_000));
        assert_eq!(blame.max_time, Some(1_700_000_000));
    }

    #[test]
    fn parses_sha256_and_previous_field() {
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
previous {parent} old/name.rs
filename new/name.rs
\tpub fn run() {{}}
"
        );
        let blame = parse_blame_porcelain(raw.as_bytes()).expect("parse sha256");
        assert_eq!(blame.lines.len(), 1);
        let (line, commit) = blame.line_info(0).unwrap();
        assert_eq!(commit.hash, sha256);
        assert_eq!(commit.short_hash, "01234567");
        assert_eq!(line.previous, Some((parent.to_owned(), "old/name.rs".to_owned())));
        assert_eq!(line.filename, "new/name.rs");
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

    #[test]
    fn real_git_blame_annotates_committed_and_unsaved_lines_and_fetches_message() {
        if !has("git") {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let run_git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .env("GIT_AUTHOR_NAME", "Alice Dev")
                .env("GIT_AUTHOR_EMAIL", "alice@example.com")
                .env("GIT_COMMITTER_NAME", "Alice Dev")
                .env("GIT_COMMITTER_EMAIL", "alice@example.com")
                .env("GIT_AUTHOR_DATE", "1700000000 +0000")
                .env("GIT_COMMITTER_DATE", "1700000000 +0000")
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run_git(&["init"]);
        let file = dir.path().join("hello.rs");
        std::fs::write(&file, "line 1\nline 2\n").unwrap();
        run_git(&["add", "hello.rs"]);
        run_git(&["commit", "-m", "First commit\n\nDetailed body text."]);

        // Second commit adds a third line with a different author/date.
        std::fs::write(&file, "line 1\nline 2\nline 3\n").unwrap();
        let out = std::process::Command::new("git")
            .args(["commit", "-am", "Second commit"])
            .current_dir(dir.path())
            .env("GIT_AUTHOR_NAME", "Bob Ops")
            .env("GIT_AUTHOR_EMAIL", "bob@example.com")
            .env("GIT_COMMITTER_NAME", "Bob Ops")
            .env("GIT_COMMITTER_EMAIL", "bob@example.com")
            .env("GIT_AUTHOR_DATE", "1700086400 +0000")
            .env("GIT_COMMITTER_DATE", "1700086400 +0000")
            .output()
            .expect("commit 2");
        assert!(out.status.success());

        let config = AppConfig::default();
        let res = resolver();

        // Blame with unsaved in-memory edit on line 2.
        let edited = b"line 1\nline 2 edited\nline 3\n";
        let blame = git_blame(&file, Some(edited), &config, &res).expect("git blame");
        assert_eq!(blame.lines.len(), 3);
        let (_, c0) = blame.line_info(0).unwrap();
        let (_, c1) = blame.line_info(1).unwrap();
        let (_, c2) = blame.line_info(2).unwrap();
        assert_eq!(c0.author, "Alice Dev");
        assert_eq!(c0.summary, "First commit");
        assert!(!c0.is_uncommitted);
        assert!(c1.is_uncommitted);
        assert_eq!(c2.author, "Bob Ops");
        assert_eq!(c2.summary, "Second commit");
        assert!(!c2.is_uncommitted);

        // Fetch full multi-line commit message for the first commit.
        let full_msg =
            git_commit_message(&file, &c0.hash, &config, &res).expect("full commit message");
        assert!(full_msg.contains("First commit"));
        assert!(full_msg.contains("Detailed body text."));

        // Untracked file produces Untracked error.
        let untracked = dir.path().join("new.rs");
        std::fs::write(&untracked, "brand new\n").unwrap();
        assert_eq!(git_blame(&untracked, None, &config, &res), Err(BlameError::Untracked));

        // File outside a git repo produces NotAGitRepo.
        let outside_dir = tempfile::tempdir().expect("outside");
        let outside_file = outside_dir.path().join("plain.txt");
        std::fs::write(&outside_file, "hi\n").unwrap();
        assert_eq!(git_blame(&outside_file, None, &config, &res), Err(BlameError::NotAGitRepo));
    }
}
