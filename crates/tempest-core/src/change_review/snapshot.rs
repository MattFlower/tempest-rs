//! Point-in-time file and diff snapshots saved alongside each Change Review.
//!
//! Because agents often edit the worktree immediately after a review runs (and
//! reviews include uncommitted edits that may never exist in git history),
//! saving the diff and file contents as they stood when the review ran lets
//! the Change Reviews screen open file links at their exact review-time state.

use std::collections::{BTreeMap, HashSet};
use std::io::Read as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::scope::{ChangeScope, relative_path};
use super::{Finding, REVIEWS_DIR, ReviewReport, Tier, reviews_dir, valid_id};
use crate::config::{Paths, write_atomic_private_under};
use crate::pr::unified_diff::{DiffFile, parse_unified_diff_raw};
use crate::process::run_with_timeout;
use crate::vcs::git_changes::ChangeType;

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
    /// Full file text is unavailable (e.g. exceeded snapshot budget or clean-filtered),
    /// but the file's review-time diff is available.
    DiffOnly,
}

impl FileSnapshotOrigin {
    pub fn label(&self) -> String {
        match self {
            Self::ReviewSnapshot => "At review time".to_owned(),
            Self::GitCommit(short) => format!("At commit {short}"),
            Self::CurrentWorktree => "Current worktree (snapshot unavailable)".to_owned(),
            Self::DeletedInReview => "Deleted in change".to_owned(),
            Self::DiffOnly => "Diff only (file unavailable)".to_owned(),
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

/// Validate `bytes` as strict text matching `tempest_core::files::is_text`
/// (no NUL byte anywhere in `bytes` and valid UTF-8). When `hit_cap` is true,
/// an incomplete multi-byte UTF-8 sequence split right at the truncation
/// boundary is trimmed cleanly rather than rejected.
fn decode_strict_text(bytes: &[u8], hit_cap: bool) -> Option<String> {
    if bytes.contains(&0) {
        return None;
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => Some(text.to_owned()),
        Err(err) if hit_cap && err.error_len().is_none() => {
            std::str::from_utf8(&bytes[..err.valid_up_to()]).ok().map(str::to_owned)
        }
        Err(_) => None,
    }
}

/// Return the subset of `paths` that have a Git `filter` attribute set in
/// `.gitattributes` (clean/smudge filters). Working-copy bytes of filtered
/// files are never archived directly because Git's clean filter may redact
/// secrets that exist in the raw working copy.
fn clean_filtered_paths(worktree: &Path, paths: &[String]) -> HashSet<String> {
    if paths.is_empty() || !worktree.is_dir() {
        return HashSet::new();
    }
    let mut out_set = HashSet::new();
    // Batch in chunks so command lines never hit OS argument limits.
    for chunk in paths.chunks(200) {
        let Ok(output) = Command::new("git")
            .args(["check-attr", "-z", "filter", "--"])
            .args(chunk)
            .current_dir(worktree)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let mut parts = output.stdout.split(|&b| b == 0);
        let _ = parts.next_back();
        while let (Some(path_b), Some(attr_b), Some(val_b)) =
            (parts.next(), parts.next(), parts.next())
        {
            let Ok(path_s) = std::str::from_utf8(path_b) else { continue };
            let Ok(attr_s) = std::str::from_utf8(attr_b) else { continue };
            let Ok(val_s) = std::str::from_utf8(val_b) else { continue };
            if attr_s == "filter" && !matches!(val_s, "unspecified" | "unset") {
                out_set.insert(path_s.to_owned());
            }
        }
    }
    out_set
}

/// Open a plain (non-symlink, non-FIFO) file at relative path `rel` inside
/// `worktree` by traversing every directory component via descriptor-relative
/// `openat(..., O_DIRECTORY | O_NOFOLLOW)` so no symlink race can occur.
#[cfg(unix)]
fn open_plain_file_pinned(worktree: &Path, rel: &str) -> Option<std::fs::File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let c_root = CString::new(worktree.as_os_str().as_bytes()).ok()?;
    // SAFETY: `c_root` is a valid NUL-terminated path; opens the worktree root directory.
    let root_raw = unsafe {
        libc::open(c_root.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)
    };
    if root_raw < 0 {
        return None;
    }
    let mut dir_fd = unsafe { OwnedFd::from_raw_fd(root_raw) };
    let mut parts = rel.split('/').peekable();
    while let Some(part) = parts.next() {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        let c_part = CString::new(part.as_bytes()).ok()?;
        if parts.peek().is_some() {
            // Traverse subdirectory pinned to parent fd, refusing symlinks.
            let next_raw = unsafe {
                libc::openat(
                    dir_fd.as_raw_fd(),
                    c_part.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if next_raw < 0 {
                return None;
            }
            dir_fd = unsafe { OwnedFd::from_raw_fd(next_raw) };
        } else {
            // Open leaf file pinned to parent fd, refusing symlinks and avoiding FIFO hang.
            let file_raw = unsafe {
                libc::openat(
                    dir_fd.as_raw_fd(),
                    c_part.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                )
            };
            if file_raw < 0 {
                return None;
            }
            let file = unsafe { std::fs::File::from_raw_fd(file_raw) };
            let meta = file.metadata().ok()?;
            if !meta.file_type().is_file() {
                return None;
            }
            return Some(file);
        }
    }
    None
}

#[cfg(not(unix))]
fn open_plain_file_pinned(worktree: &Path, rel: &str) -> Option<std::fs::File> {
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
    std::fs::File::open(&cur).ok()
}

/// Read up to `max_bytes` of a plain (non-symlink, non-FIFO) strict UTF-8 text
/// file inside `worktree` at relative path `rel`. Rejects symlinks anywhere
/// along `rel`, non-regular files (pipes/devices), NUL bytes anywhere in the
/// read buffer, and invalid UTF-8.
fn read_text_bounded_in_worktree(
    worktree: &Path,
    rel: &str,
    max_bytes: usize,
) -> Option<SnapshotFile> {
    if max_bytes == 0 {
        return None;
    }
    let file = open_plain_file_pinned(worktree, rel)?;
    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    file.take(limit).read_to_end(&mut buf).ok()?;
    let read_truncated = buf.len() > max_bytes;
    if read_truncated {
        buf.truncate(max_bytes);
    }
    let content = decode_strict_text(&buf, read_truncated)?;
    Some(SnapshotFile { content, truncated: read_truncated })
}

fn is_request_citation(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    if lower == "request" {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("request") {
        // Treat `"request (paragraph 2)"`, `"request: ..."`, `"request, ..."` as
        // request citations, but NOT filenames like `"request.rs"` or `"requests/client.py"`.
        return rest.chars().next().is_some_and(|ch| {
            ch.is_whitespace() || matches!(ch, '(' | ':' | ',' | ';' | '-' | '–')
        });
    }
    false
}

/// Parse a `path:line` (or `path:line-end`, `path (symbol)`, or `docs/Design Notes.md:12`)
/// reference such as a checker's `source` or `passage_source`.
/// Returns `None` for request citations or invalid/escaping paths.
pub fn parse_source_location(worktree: &Path, raw: &str) -> Option<(String, Option<usize>)> {
    let trimmed = raw.trim().trim_matches('`').trim();
    if trimmed.is_empty() || is_request_citation(trimmed) {
        return None;
    }
    // Strip a trailing parenthetical annotation such as `src/a.rs (some_function)`
    // or `docs/Design Notes.md:12 (section 2)` while keeping spaces inside filenames.
    let without_note = if trimmed.ends_with(')') {
        match trimmed.rfind(" (") {
            Some(at) => trimmed[..at].trim(),
            None => trimmed,
        }
    } else {
        trimmed
    };
    let clean = without_note.trim_matches(|c: char| matches!(c, '`' | ',' | ';')).trim();
    if clean.is_empty() || is_request_citation(clean) {
        return None;
    }
    // Split off a trailing `:line` or `:line-end` if present.
    let (path_part, line) = match clean.rsplit_once(':') {
        Some((prefix, suffix)) => {
            let line_str = suffix.split(['-', '–']).next().unwrap_or(suffix).trim();
            if let Ok(n) = line_str.parse::<usize>()
                && n > 0
            {
                (prefix.trim(), Some(n))
            } else {
                (clean, None)
            }
        }
        None => (clean, None),
    };
    let rel = relative_path(worktree, path_part)?;
    Some((rel, line))
}

/// Capture the diff and changed files from `worktree` at the start of a review,
/// before any edits can happen while the reviewers run. Clean-filtered files
/// are skipped so unredacted working-copy secrets are never archived.
pub fn capture_initial_snapshot(review_id: &str, scope: &ChangeScope) -> ReviewSnapshot {
    let (diff_slice, diff_truncated) = truncate_utf8(&scope.diff_text, MAX_DIFF_BYTES);
    let candidate_paths: Vec<String> =
        scope.files.iter().filter_map(|f| relative_path(&scope.worktree, &f.path)).collect();
    let filtered = clean_filtered_paths(&scope.worktree, &candidate_paths);

    let mut files = BTreeMap::new();
    let mut total_bytes = 0usize;
    for rel in candidate_paths {
        if filtered.contains(&rel) {
            continue;
        }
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

/// Ensure files referenced by non-withheld findings or their checker citations
/// are present in `snapshot.files` (within budget). Because every changed file
/// was already captured at review start by [`capture_initial_snapshot`], any
/// remaining cited file is unchanged since `snapshot.head` and is read directly
/// from `git show <head>:<rel>`, which preserves exact review-start contents
/// (immune to mid-review edits), respects Git clean filters, and never archives
/// untracked or gitignored files.
pub fn augment_snapshot_for_findings(
    worktree: &Path,
    findings: &[Finding],
    snapshot: &mut ReviewSnapshot,
) {
    if snapshot.head.is_empty() {
        return;
    }
    let mut total_bytes: usize = snapshot.files.values().map(|f| f.content.len()).sum();
    let mut needed = Vec::new();
    for finding in findings.iter().filter(|f| f.tier != Tier::Withheld) {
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
        if let GitShowResult::Text(snap) =
            run_git_show_bounded(worktree, &format!("{}:{rel}", snapshot.head), remaining)
        {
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

enum GitShowResult {
    Text(SnapshotFile),
    Binary,
    Unavailable,
}

/// Stream at most `max_bytes + 1` bytes from `git show <spec>` so a huge blob
/// in git history is never buffered in full just to truncate it.
fn run_git_show_bounded(worktree: &Path, spec: &str, max_bytes: usize) -> GitShowResult {
    if max_bytes == 0 || !worktree.is_dir() {
        return GitShowResult::Unavailable;
    }
    let Ok(mut child) = Command::new("git")
        .args(["show", spec])
        .current_dir(worktree)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return GitShowResult::Unavailable;
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return GitShowResult::Unavailable;
    };
    let limit = (max_bytes as u64).saturating_add(1);
    let mut buf = Vec::new();
    let read_ok = stdout.take(limit).read_to_end(&mut buf).is_ok();
    let hit_cap = buf.len() > max_bytes;
    if hit_cap {
        let _ = child.kill();
        let _ = child.wait();
    } else {
        let deadline = Instant::now() + GIT_SHOW_TIMEOUT;
        let exit_ok = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.success(),
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => break false,
            }
        };
        if !read_ok || !exit_ok {
            return GitShowResult::Unavailable;
        }
    }
    if !read_ok {
        return GitShowResult::Unavailable;
    }
    if hit_cap {
        buf.truncate(max_bytes);
    }
    match decode_strict_text(&buf, hit_cap) {
        Some(content) => GitShowResult::Text(SnapshotFile { content, truncated: hit_cap }),
        None => GitShowResult::Binary,
    }
}

/// Find `rel_path` in `diff_text` and accurately determine whether *this*
/// file's diff was truncated:
/// - In a truncated combined diff, only the **last** parsed file had its hunks
///   cut off (earlier files were followed by another `diff --git` header and
///   are complete).
/// - If `rel_path` is not present in a truncated combined diff, `file_diff_truncated`
///   is `true` when `snapshot_truncated` is `true` so callers know the patch may
///   have fallen past the 2 MiB cutoff.
fn find_diff_file_with_truncation(
    diff_text: &str,
    snapshot_truncated: bool,
    rel_path: &str,
) -> (Option<DiffFile>, bool) {
    if diff_text.is_empty() {
        return (None, snapshot_truncated);
    }
    let files = parse_unified_diff_raw(diff_text);
    let last_idx = files.len().saturating_sub(1);
    for (idx, file) in files.into_iter().enumerate() {
        if file.path == rel_path || file.old_path.as_deref() == Some(rel_path) {
            let this_truncated = snapshot_truncated && idx == last_idx;
            return (Some(file), this_truncated);
        }
    }
    (None, snapshot_truncated)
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
    find_diff_file_with_truncation(&patch, false, rel).0
}

/// Load a file as it stood when `report` ran, preferring:
/// 1. The saved review snapshot (`<id>.snapshot.json`), which includes uncommitted edits
///    (and detects uncommitted deletions from the saved deletion diff before consulting HEAD).
/// 2. `git show <report.head>:<rel_path>` (bounded stream fallback for older reports
///    and clean-filtered files).
/// 3. The live plain file in `report.worktree` on disk (skipping clean-filtered files).
/// 4. If file contents are absent but a diff is available, returns that diff
///    with `DeletedInReview` (when status is Deleted) or `DiffOnly`.
pub fn load_file_at_review(
    paths: &Paths,
    report: &ReviewReport,
    file_path: &str,
) -> Result<ResolvedReviewFile, String> {
    let worktree = Path::new(&report.worktree);
    let rel = relative_path(worktree, file_path)
        .ok_or_else(|| format!("Invalid file path '{file_path}'."))?;

    let snapshot = load_snapshot(paths, &report.id);
    let (mut diff, diff_truncated) = match snapshot.as_ref() {
        Some(snap) => find_diff_file_with_truncation(&snap.diff_text, snap.diff_truncated, &rel),
        None => (None, false),
    };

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

    // If the snapshot explicitly records that this file was deleted in the
    // reviewed change (including an uncommitted deletion while HEAD still has
    // the file), show the deletion diff rather than falling back to HEAD.
    if snapshot.is_some() && diff.as_ref().is_some_and(|d| d.status == ChangeType::Deleted) {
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

    // Fallback 1: git commit recorded as `report.head` (bounded stream, already clean-filtered).
    if !report.head.is_empty() {
        match run_git_show_bounded(worktree, &format!("{}:{rel}", report.head), MAX_FILE_BYTES) {
            GitShowResult::Binary => {
                return Err(format!(
                    "'{rel}' is binary or not valid UTF-8 and cannot be previewed as text."
                ));
            }
            GitShowResult::Text(snap_file) => {
                if diff.is_none() {
                    diff = git_diff_for_file(worktree, &report.base, &report.head, &rel);
                }
                let short: String = report.head.chars().take(8).collect();
                return Ok(ResolvedReviewFile {
                    path: rel,
                    content: snap_file.content,
                    truncated: snap_file.truncated,
                    diff_truncated,
                    file_missing: false,
                    origin: FileSnapshotOrigin::GitCommit(short),
                    diff,
                });
            }
            GitShowResult::Unavailable => {}
        }
    }

    // Fallback 2: current plain file on disk (never following symlinks, and never
    // reading raw working-copy bytes for files with a Git clean filter).
    let is_clean_filtered = !clean_filtered_paths(worktree, std::slice::from_ref(&rel)).is_empty();
    if !is_clean_filtered
        && let Some(snap_file) = read_text_bounded_in_worktree(worktree, &rel, MAX_FILE_BYTES)
    {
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

    // Fallback 3: file contents unavailable, but we have a saved or git-recorded diff.
    if diff.is_none() {
        diff = git_diff_for_file(worktree, &report.base, &report.head, &rel);
    }
    if let Some(ref found_diff) = diff {
        let origin = if found_diff.status == ChangeType::Deleted {
            FileSnapshotOrigin::DeletedInReview
        } else {
            FileSnapshotOrigin::DiffOnly
        };
        return Ok(ResolvedReviewFile {
            path: rel,
            content: String::new(),
            truncated: false,
            diff_truncated,
            file_missing: true,
            origin,
            diff,
        });
    }

    Err(format!("Could not load '{rel}' from the review snapshot, git history, or disk."))
}
