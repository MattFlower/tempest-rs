//! Point-in-time file and diff snapshots saved alongside each Change Review.
//!
//! Because agents often edit the worktree immediately after a review runs (and
//! reviews include uncommitted edits that may never exist in git history),
//! saving the diff and file contents as they stood when the review ran lets
//! the Change Reviews screen open file links at their exact review-time state.

use std::collections::BTreeMap;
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
}

impl FileSnapshotOrigin {
    pub fn label(&self) -> String {
        match self {
            Self::ReviewSnapshot => "At review time".to_owned(),
            Self::GitCommit(short) => format!("At commit {short}"),
            Self::CurrentWorktree => "Current worktree (snapshot unavailable)".to_owned(),
        }
    }
}

/// Resolved file contents and optional review-time diff for one finding link.
#[derive(Clone, Debug)]
pub struct ResolvedReviewFile {
    pub path: String,
    pub content: String,
    pub truncated: bool,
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

fn read_text_bounded(path: &Path, max_bytes: usize) -> Option<SnapshotFile> {
    let bytes = std::fs::read(path).ok()?;
    // Skip binary files (NUL byte in prefix).
    let probe_len = bytes.len().min(8192);
    if bytes[..probe_len].contains(&0) {
        return None;
    }
    let (slice, truncated) =
        if bytes.len() > max_bytes { (&bytes[..max_bytes], true) } else { (&bytes[..], false) };
    let text = String::from_utf8_lossy(slice).into_owned();
    Some(SnapshotFile { content: text, truncated })
}

/// Parse a `path:line` (or `path:line-end`) reference such as a checker's
/// `source` or `passage_source`. Returns `None` for `"request"` or invalid paths.
pub fn parse_source_location(worktree: &Path, raw: &str) -> Option<(String, Option<usize>)> {
    let trimmed = raw.trim().trim_matches('`');
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("request") {
        return None;
    }
    // Split off a trailing `:line` or `:line-end` if present.
    let (path_part, line) = match trimmed.rsplit_once(':') {
        Some((prefix, suffix)) => {
            let line_str = suffix.split(['-', '–']).next().unwrap_or(suffix).trim();
            if let Ok(n) = line_str.parse::<usize>()
                && n > 0
            {
                (prefix, Some(n))
            } else {
                (trimmed, None)
            }
        }
        None => (trimmed, None),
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
        if let Some(snap) = read_text_bounded(&scope.worktree.join(&rel), remaining) {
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
        if let Some(snap) = read_text_bounded(&worktree.join(&rel), remaining) {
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

/// Load a file as it stood when `report` ran, preferring:
/// 1. The saved review snapshot (`<id>.snapshot.json`), which includes uncommitted edits.
/// 2. `git show <report.head>:<rel_path>` (for older reports created before snapshots).
/// 3. The live file in `report.worktree` on disk.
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

    if let Some(snap_file) = snapshot.as_ref().and_then(|snap| snap.files.get(&rel)) {
        return Ok(ResolvedReviewFile {
            path: rel,
            content: snap_file.content.clone(),
            truncated: snap_file.truncated,
            origin: FileSnapshotOrigin::ReviewSnapshot,
            diff,
        });
    }

    // Fallback 1: git commit recorded as `report.head`.
    if !report.head.is_empty()
        && let Some(stdout) =
            run_git_readonly(worktree, &["show", &format!("{}:{rel}", report.head)])
    {
        if diff.is_none()
            && !report.base.is_empty()
            && let Some(patch) = run_git_readonly(
                worktree,
                &[
                    "diff",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-relative",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                    &report.base,
                    &report.head,
                    "--",
                    &rel,
                ],
            )
        {
            diff = find_diff_file(&patch, &rel);
        }
        let (slice, truncated) = truncate_utf8(&stdout, MAX_FILE_BYTES);
        let short: String = report.head.chars().take(8).collect();
        return Ok(ResolvedReviewFile {
            path: rel,
            content: slice.to_owned(),
            truncated,
            origin: FileSnapshotOrigin::GitCommit(short),
            diff,
        });
    }

    // Fallback 2: current file on disk in the worktree.
    let disk_path = worktree.join(&rel);
    if let Some(snap_file) = read_text_bounded(&disk_path, MAX_FILE_BYTES) {
        return Ok(ResolvedReviewFile {
            path: rel,
            content: snap_file.content,
            truncated: snap_file.truncated,
            origin: FileSnapshotOrigin::CurrentWorktree,
            diff,
        });
    }

    Err(format!("Could not load '{rel}' from the review snapshot, git history, or disk."))
}
