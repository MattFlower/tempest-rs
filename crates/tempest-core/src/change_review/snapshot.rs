//! Point-in-time file and diff snapshots saved alongside each Change Review.
//!
//! Because agents often edit the worktree immediately after a review runs (and
//! reviews include uncommitted edits that may never exist in git history),
//! saving the diff and file contents as they stood when the review ran lets
//! the Change Reviews screen open file links at their exact review-time state.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::scope::{ChangeScope, relative_path};
use super::{Finding, REVIEWS_DIR, ReviewReport, reviews_dir, valid_id};
use crate::config::{Paths, write_atomic_private_under};
use crate::pr::unified_diff::{DiffFile, parse_unified_diff_raw};
use crate::process::run_with_timeout;

/// Cap on the saved unified diff text (2 MiB).
const MAX_DIFF_BYTES: usize = 2 * 1024 * 1024;
/// Cap per snapshotted file (512 KiB).
const MAX_FILE_BYTES: usize = 512 * 1024;
/// Cap across all snapshotted files in one review (4 MiB).
const MAX_TOTAL_FILE_BYTES: usize = 4 * 1024 * 1024;
const GIT_SHOW_TIMEOUT: Duration = Duration::from_secs(10);

/// One file's text captured when a review ran.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotFile {
    pub content: String,
    #[serde(default)]
    pub truncated: bool,
}

/// Saved point-in-time diff and file contents for one review.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewSnapshot {
    pub review_id: String,
    pub worktree: String,
    pub base: String,
    pub head: String,
    #[serde(default)]
    pub diff_text: String,
    #[serde(default)]
    pub diff_truncated: bool,
    #[serde(default)]
    pub files: BTreeMap<String, SnapshotFile>,
}

/// Where the file content shown in the review file viewer came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileSnapshotOrigin {
    /// Exact snapshot saved when the review ran (including uncommitted edits).
    ReviewSnapshot,
    /// Historical commit recorded in `report.head` (fallback for older reviews).
    GitCommit(String),
    /// Current file on disk in the worktree (last-resort fallback).
    CurrentWorktree,
    /// The file was deleted in the reviewed change; only its review-time diff is available.
    DeletedInReview,
}

impl FileSnapshotOrigin {
    pub fn label(&self) -> String {
        match self {
            Self::ReviewSnapshot => "At review time".to_owned(),
            Self::GitCommit(short) => format!("At commit {short}"),
            Self::CurrentWorktree => "Current worktree (snapshot unavailable)".to_owned(),
            Self::DeletedInReview => "Deleted in change".to_owned(),
        }
    }
}

/// Resolved file contents and optional review-time diff for one finding link.
#[derive(Clone, Debug)]
pub struct ResolvedReviewFile {
    pub path: String,
    pub content: String,
    pub truncated: bool,
    pub diff_truncated: bool,
    pub file_missing: bool,
    pub origin: FileSnapshotOrigin,
    pub diff: Option<DiffFile>,
}

fn truncate_utf8(text: &str, max_bytes: usize) -> (&str, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

fn is_binary_prefix(bytes: &[u8]) -> bool {
    let probe_len = bytes.len().min(8192);
    bytes[..probe_len].contains(&0)
}

/// Read up to `max_bytes` of a plain (non-symlink, non-FIFO) text file inside
/// `worktree` at relative path `rel`. Rejects symlinks anywhere along `rel`,
/// non-regular files (such as pipes or devices), and binary files, and bounds
/// the final UTF-8 string to at most `max_bytes` bytes even after lossy decoding.
fn read_text_bounded_in_worktree(
    worktree: &Path,
    rel: &str,
    max_bytes: usize,
) -> Option<SnapshotFile> {
    if max_bytes == 0 {
        return None;
    }
    // Verify no component inside `worktree` is a symlink, and the leaf is a
    // regular file (never a symlink, pipe, socket, or device).
    let mut cur = worktree.to_path_buf();
    let mut parts = rel.split('/').peekable();
    while let Some(part) = parts.next() {
        cur.push(part);
        let meta = std::fs::symlink_metadata(&cur).ok()?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            return None;
        }
        if parts.peek().is_some() {
            if !ft.is_dir() {
                return None;
            }
        } else if !ft.is_file() {
            return None;
        }
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(&cur).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() {
        return None;
    }

    // Read at most `max_bytes + 1` bytes so we never pull a huge file into
    // memory just to discard or truncate it.
    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    file.take(limit).read_to_end(&mut buf).ok()?;
    if is_binary_prefix(&buf) {
        return None;
    }
    let read_truncated = buf.len() > max_bytes;
    if read_truncated {
        buf.truncate(max_bytes);
    }
    let decoded = String::from_utf8_lossy(&buf);
    // Lossy decoding replaces invalid bytes with 3-byte U+FFFD; enforce the
    // byte cap on the resulting UTF-8 text as well.
    let (bounded, utf8_truncated) = truncate_utf8(&decoded, max_bytes);
    Some(SnapshotFile { content: bounded.to_owned(), truncated: read_truncated || utf8_truncated })
}

/// Parse a `path:line` (or `path:line-end`, or `path (symbol)`) reference such
/// as a checker's `source` or `passage_source`, matching `decide::Sources::has_quote`.
/// Returns `None` for request citations or invalid/escaping paths.
pub fn parse_source_location(worktree: &Path, raw: &str) -> Option<(String, Option<usize>)> {
    let trimmed = raw.trim().trim_matches('`').trim();
    if trimmed.is_empty() || trimmed.to_ascii_lowercase().starts_with("request") {
        return None;
    }
    // Match `decide.rs`: take the first whitespace-separated token so annotations
    // like `src/a.rs (some_function)` or `src/a.rs:12-14 (note)` resolve to `src/a.rs`.
    let token = trimmed
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .trim_matches(|c: char| matches!(c, '`' | ',' | ';' | '(' | ')'));
    if token.is_empty() || token.to_ascii_lowercase().starts_with("request") {
        return None;
    }
    // Split off a trailing `:line` or `:line-end` if present.
    let (path_part, line) = match token.rsplit_once(':') {
        Some((prefix, suffix)) => {
            let line_str = suffix.split(['-', '–']).next().unwrap_or(suffix).trim();
            if let Ok(n) = line_str.parse::<usize>()
                && n > 0
            {
                (prefix, Some(n))
            } else {
                (token, None)
            }
        }
        None => (token, None),
    };
    let rel = relative_path(worktree, path_part)?;
    Some((rel, line))
}

/// Capture the diff and changed files from `worktree` at the start of a review,
/// before any edits can happen while the reviewers run.
pub fn capture_initial_snapshot(review_id: &str, scope: &ChangeScope) -> ReviewSnapshot {
    let (diff_slice, diff_truncated) = truncate_utf8(&scope.diff_text, MAX_DIFF_BYTES);
    let mut files = BTreeMap::new();
    let mut total_bytes = 0usize;
    for diff_file in &scope.files {
        let Some(rel) = relative_path(&scope.worktree, &diff_file.path) else {
            continue;
        };
        if total_bytes >= MAX_TOTAL_FILE_BYTES {
            break;
        }
        let remaining = (MAX_TOTAL_FILE_BYTES - total_bytes).min(MAX_FILE_BYTES);
        if let Some(snap) = read_text_bounded_in_worktree(&scope.worktree, &rel, remaining) {
            total_bytes += snap.content.len();
            files.insert(rel, snap);
        }
    }
    ReviewSnapshot {
        review_id: review_id.to_owned(),
        worktree: scope.worktree.to_string_lossy().into_owned(),
        base: scope.base.clone(),
        head: scope.head.clone(),
        diff_text: diff_slice.to_owned(),
        diff_truncated,
        files,
    }
}

/// Ensure every file referenced by any finding or checker citation is present
/// in `snapshot.files` (when still under the budget).
pub fn augment_snapshot_for_findings(
    worktree: &Path,
    findings: &[Finding],
    snapshot: &mut ReviewSnapshot,
) {
    let mut total_bytes: usize = snapshot.files.values().map(|f| f.content.len()).sum();
    let mut needed = Vec::new();
    for finding in findings {
        if let Some(rel) = relative_path(worktree, &finding.file) {
            needed.push(rel);
        }
        if let Some(check) = &finding.check {
            if let Some((rel, _)) = parse_source_location(worktree, &check.source) {
                needed.push(rel);
            }
            if let Some((rel, _)) = parse_source_location(worktree, &check.passage_source) {
                needed.push(rel);
            }
        }
    }
    for rel in needed {
        if snapshot.files.contains_key(&rel) {
            continue;
        }
        if total_bytes >= MAX_TOTAL_FILE_BYTES {
            break;
        }
        let remaining = (MAX_TOTAL_FILE_BYTES - total_bytes).min(MAX_FILE_BYTES);
        if let Some(snap) = read_text_bounded_in_worktree(worktree, &rel, remaining) {
            total_bytes += snap.content.len();
            snapshot.files.insert(rel, snap);
        }
    }
}

/// Save a review's snapshot beside its report (private `0600`).
pub fn save_snapshot(paths: &Paths, snapshot: &ReviewSnapshot) -> Result<(), String> {
    if !valid_id(&snapshot.review_id) {
        return Err(format!("'{}' is not a review's id.", snapshot.review_id));
    }
    let json = serde_json::to_vec(snapshot).map_err(|e| e.to_string())?;
    write_atomic_private_under(
        paths.root(),
        &[REVIEWS_DIR],
        &format!("{}.snapshot.json", snapshot.review_id),
        &json,
    )
    .map(|_| ())
    .map_err(|e| format!("The review snapshot could not be saved: {e}"))
}

/// Load a saved snapshot for `review_id`, if one exists.
pub fn load_snapshot(paths: &Paths, review_id: &str) -> Option<ReviewSnapshot> {
    if !valid_id(review_id) {
        return None;
    }
    let bytes =
        std::fs::read(reviews_dir(paths).join(format!("{review_id}.snapshot.json"))).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn run_git_readonly(worktree: &Path, args: &[&str]) -> Option<String> {
    if !worktree.is_dir() {
        return None;
    }
    let mut command = Vec::with_capacity(args.len() + 1);
    command.push("git".to_owned());
    command.extend(args.iter().map(|s| (*s).to_owned()));
    let out = run_with_timeout(&command, None, Some(worktree), None, GIT_SHOW_TIMEOUT)?;
    if out.timed_out || out.exit_code != Some(0) {
        return None;
    }
    Some(out.stdout)
}

fn find_diff_file(diff_text: &str, rel_path: &str) -> Option<DiffFile> {
    if diff_text.is_empty() {
        return None;
    }
    parse_unified_diff_raw(diff_text)
        .into_iter()
        .find(|file| file.path == rel_path || file.old_path.as_deref() == Some(rel_path))
}

fn git_diff_for_file(worktree: &Path, base: &str, head: &str, rel: &str) -> Option<DiffFile> {
    if base.is_empty() || head.is_empty() {
        return None;
    }
    let patch = run_git_readonly(
        worktree,
        &[
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-relative",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            base,
            head,
            "--",
            rel,
        ],
    )?;
    find_diff_file(&patch, rel)
}

/// Load a file as it stood when `report` ran, preferring:
/// 1. The saved review snapshot (`<id>.snapshot.json`), which includes uncommitted edits.
/// 2. `git show <report.head>:<rel_path>` (for older reports created before snapshots).
/// 3. The live plain file in `report.worktree` on disk.
/// 4. If the file was deleted in the change (no file contents) but its diff is
///    available, returns that diff with `file_missing = true`.
pub fn load_file_at_review(
    paths: &Paths,
    report: &ReviewReport,
    file_path: &str,
) -> Result<ResolvedReviewFile, String> {
    let worktree = Path::new(&report.worktree);
    let rel = relative_path(worktree, file_path)
        .ok_or_else(|| format!("Invalid file path '{file_path}'."))?;

    let snapshot = load_snapshot(paths, &report.id);
    let mut diff = snapshot.as_ref().and_then(|snap| find_diff_file(&snap.diff_text, &rel));
    let diff_truncated =
        diff.is_some() && snapshot.as_ref().is_some_and(|snap| snap.diff_truncated);

    if let Some(snap_file) = snapshot.as_ref().and_then(|snap| snap.files.get(&rel)) {
        return Ok(ResolvedReviewFile {
            path: rel,
            content: snap_file.content.clone(),
            truncated: snap_file.truncated,
            diff_truncated,
            file_missing: false,
            origin: FileSnapshotOrigin::ReviewSnapshot,
            diff,
        });
    }

    // Fallback 1: git commit recorded as `report.head`.
    if !report.head.is_empty()
        && let Some(stdout) =
            run_git_readonly(worktree, &["show", &format!("{}:{rel}", report.head)])
    {
        if is_binary_prefix(stdout.as_bytes()) {
            return Err(format!("'{rel}' is a binary file and cannot be previewed as text."));
        }
        if diff.is_none() {
            diff = git_diff_for_file(worktree, &report.base, &report.head, &rel);
        }
        let (slice, truncated) = truncate_utf8(&stdout, MAX_FILE_BYTES);
        let short: String = report.head.chars().take(8).collect();
        return Ok(ResolvedReviewFile {
            path: rel,
            content: slice.to_owned(),
            truncated,
            diff_truncated,
            file_missing: false,
            origin: FileSnapshotOrigin::GitCommit(short),
            diff,
        });
    }

    // Fallback 2: current plain file on disk in the worktree (never following symlinks).
    if let Some(snap_file) = read_text_bounded_in_worktree(worktree, &rel, MAX_FILE_BYTES) {
        return Ok(ResolvedReviewFile {
            path: rel,
            content: snap_file.content,
            truncated: snap_file.truncated,
            diff_truncated,
            file_missing: false,
            origin: FileSnapshotOrigin::CurrentWorktree,
            diff,
        });
    }

    // Fallback 3: file was deleted in the change (absent from snapshot files,
    // HEAD, and disk), but we have its saved or git-recorded deletion diff.
    if diff.is_none() {
        diff = git_diff_for_file(worktree, &report.base, &report.head, &rel);
    }
    if diff.is_some() {
        return Ok(ResolvedReviewFile {
            path: rel,
            content: String::new(),
            truncated: false,
            diff_truncated,
            file_missing: true,
            origin: FileSnapshotOrigin::DeletedInReview,
            diff,
        });
    }

    Err(format!("Could not load '{rel}' from the review snapshot, git history, or disk."))
}
