//! Point-in-time file and diff snapshots saved alongside each Change Review.
//!
//! Because agents often edit the worktree immediately after a review runs (and
//! reviews include uncommitted edits that may never exist in git history),
//! saving the diff and file contents as they stood when the review ran lets
//! the Change Reviews screen open file links at their exact review-time state.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::eval_capture::{ALLOWED_CAPTURE_SPLIT, EvalPairCapture, PAIR_CAPTURE_SCHEMA_VERSION};
use super::scope::{ChangeScope, relative_path};
use super::{Finding, REVIEWS_DIR, ReviewReport, Tier, reviews_dir, valid_id};
use crate::config::{Paths, write_atomic_private_under};
use crate::pr::unified_diff::{DiffFile, parse_unified_diff_raw};
use crate::process::run_with_timeout;
use crate::vcs::git_changes::ChangeType;

/// Cap on the saved unified diff text (2 MiB).
const MAX_DIFF_BYTES: usize = 2 * 1024 * 1024;
/// Cap per snapshotted file (512 KiB).
pub(crate) const MAX_FILE_BYTES: usize = 512 * 1024;
/// Cap across all snapshotted files in one review (4 MiB).
pub(crate) const MAX_TOTAL_FILE_BYTES: usize = 4 * 1024 * 1024;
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

fn is_strict_git_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit())
}

fn validate_capture_relative_path(path: &str) -> Option<String> {
    if path.is_empty()
        || path != path.trim()
        || path.starts_with('/')
        || path.contains('\\')
        || path.contains('\0')
    {
        return None;
    }
    for segment in path.split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.eq_ignore_ascii_case(".git")
        {
            return None;
        }
    }
    Some(path.to_owned())
}

fn verify_reviewed_tree_oid(
    repo: &Path,
    git: &Path,
    reviewed_tree: Option<&str>,
) -> Result<String, String> {
    let Some(tree_oid) = reviewed_tree.filter(|t| !t.is_empty()) else {
        return Err(
            "evaluation pair snapshot augmentation refused: missing reviewedTree OID".to_owned()
        );
    };
    if !repo.is_dir() || !is_strict_git_oid(tree_oid) {
        return Err(
            "evaluation pair snapshot augmentation refused: invalid reviewedTree OID".to_owned()
        );
    }
    let Some(obj_type) = run_git_readonly_with(repo, git, &["cat-file", "-t", tree_oid]) else {
        return Err(
            "evaluation pair snapshot augmentation refused: unavailable reviewedTree object"
                .to_owned(),
        );
    };
    if obj_type.trim() != "tree" {
        return Err(
            "evaluation pair snapshot augmentation refused: reviewedTree OID is not a git tree"
                .to_owned(),
        );
    }
    Ok(tree_oid.to_owned())
}

fn parse_check_attr_complete(
    stdout: &[u8],
    expected_paths: &[String],
) -> Result<HashSet<String>, String> {
    let Some(body) = stdout.strip_suffix(&[0]) else {
        return Err(
            "evaluation pair snapshot augmentation refused: incomplete git filter attribute response"
                .to_owned(),
        );
    };
    let fields: Vec<&[u8]> = body.split(|&b| b == 0).collect();
    let (tuples, remainder) = fields.as_chunks::<3>();
    if !remainder.is_empty() || tuples.len() != expected_paths.len() {
        return Err(
            "evaluation pair snapshot augmentation refused: incomplete git filter attribute response"
                .to_owned(),
        );
    }
    let mut out_set = HashSet::new();
    for (expected, [path_b, attr_b, val_b]) in expected_paths.iter().zip(tuples) {
        let (Ok(path_s), Ok(attr_s), Ok(val_s)) =
            (std::str::from_utf8(path_b), std::str::from_utf8(attr_b), std::str::from_utf8(val_b))
        else {
            return Err(
                "evaluation pair snapshot augmentation refused: invalid git filter attribute output"
                    .to_owned(),
            );
        };
        if path_s != expected.as_str() || attr_s != "filter" || val_s.is_empty() {
            return Err(
                "evaluation pair snapshot augmentation refused: mismatched git filter attribute response"
                    .to_owned(),
            );
        }
        if !matches!(val_s, "unspecified" | "unset") {
            out_set.insert(path_s.to_owned());
        }
    }
    Ok(out_set)
}

fn clean_filtered_paths_at_tree(
    repo: &Path,
    git: &Path,
    tree_oid: &str,
    paths: &[String],
) -> Result<HashSet<String>, String> {
    let mut out_set = HashSet::new();
    if paths.is_empty() {
        return Ok(out_set);
    }
    let git_bin = git.to_string_lossy().into_owned();
    for chunk in paths.chunks(200) {
        let mut command = vec![
            git_bin.clone(),
            "--literal-pathspecs".to_owned(),
            "check-attr".to_owned(),
            "--source".to_owned(),
            tree_oid.to_owned(),
            "-z".to_owned(),
            "filter".to_owned(),
            "--".to_owned(),
        ];
        command.extend(chunk.iter().cloned());
        let Some(out) = run_with_timeout(&command, None, Some(repo), None, GIT_SHOW_TIMEOUT) else {
            return Err(
                "evaluation pair snapshot augmentation refused: failed to query git filter attributes"
                    .to_owned(),
            );
        };
        if out.timed_out || out.exit_code != Some(0) {
            return Err(
                "evaluation pair snapshot augmentation refused: failed to query git filter attributes"
                    .to_owned(),
            );
        }
        out_set.extend(parse_check_attr_complete(out.stdout.as_bytes(), chunk)?);
    }
    Ok(out_set)
}

fn ls_tree_regular_blobs(
    repo: &Path,
    git: &Path,
    tree_oid: &str,
    paths: &[String],
) -> Result<BTreeMap<String, String>, String> {
    let mut blobs = BTreeMap::new();
    if paths.is_empty() {
        return Ok(blobs);
    }
    let git_bin = git.to_string_lossy().into_owned();
    for chunk in paths.chunks(200) {
        let requested: HashSet<&str> = chunk.iter().map(String::as_str).collect();
        let mut command = vec![
            git_bin.clone(),
            "--literal-pathspecs".to_owned(),
            "ls-tree".to_owned(),
            "-z".to_owned(),
            "--full-tree".to_owned(),
            tree_oid.to_owned(),
            "--".to_owned(),
        ];
        command.extend(chunk.iter().cloned());
        let Some(out) = run_with_timeout(&command, None, Some(repo), None, GIT_SHOW_TIMEOUT) else {
            return Err(
                "evaluation pair snapshot augmentation refused: failed to inspect git tree"
                    .to_owned(),
            );
        };
        if out.timed_out || out.exit_code != Some(0) {
            return Err(
                "evaluation pair snapshot augmentation refused: failed to inspect git tree"
                    .to_owned(),
            );
        }
        if out.stdout.is_empty() {
            continue;
        }
        let Some(body) = out.stdout.as_bytes().strip_suffix(&[0]) else {
            return Err(
                "evaluation pair snapshot augmentation refused: incomplete git tree output"
                    .to_owned(),
            );
        };
        for record in body.split(|&b| b == 0) {
            let Some(tab) = record.iter().position(|&b| b == b'\t') else {
                return Err(
                    "evaluation pair snapshot augmentation refused: malformed git tree output"
                        .to_owned(),
                );
            };
            let (Ok(meta), Ok(path)) =
                (std::str::from_utf8(&record[..tab]), std::str::from_utf8(&record[tab + 1..]))
            else {
                return Err(
                    "evaluation pair snapshot augmentation refused: invalid git tree output"
                        .to_owned(),
                );
            };
            let mut fields = meta.split_whitespace();
            let (Some(mode), Some(kind), Some(oid), None) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                return Err(
                    "evaluation pair snapshot augmentation refused: malformed git tree entry"
                        .to_owned(),
                );
            };
            if !is_strict_git_oid(oid) {
                return Err("evaluation pair snapshot augmentation refused: invalid git blob OID"
                    .to_owned());
            }
            if kind == "blob" && matches!(mode, "100644" | "100755") && requested.contains(path) {
                blobs.insert(path.to_owned(), oid.to_owned());
            }
        }
    }
    Ok(blobs)
}

/// Dev-only capture helper: ensure `snapshot.files` preserves exact reviewed
/// source bytes for BOTH original sides (`side_a.file`, `side_b.file`) of every
/// visible (`fix`, `ask`, `follow_up`) accepted pair in `capture`, without
/// touching ordinary/live review snapshots or including withheld-only paths.
///
/// Strictly bound to the recorded Git tree OID (`reviewed_tree` — never an
/// arbitrary ref, never `snapshot.head`, and never live working-copy bytes or
/// live working-copy `.gitattributes`). Fails closed if `reviewed_tree` is
/// absent, invalid, or not a Git tree object, or if Git filter attribute
/// responses are incomplete. Enforces path validation, `.gitattributes` clean
/// filtering at `reviewed_tree`, regular-blob mode checks (rejecting symlinks,
/// submodules, and directories), strict UTF-8 / no-NUL text checks, and
/// `MAX_FILE_BYTES` / `MAX_TOTAL_FILE_BYTES` budgets.
pub fn augment_snapshot_for_eval_capture(
    worktree: &Path,
    reviewed_tree: Option<&str>,
    capture: &EvalPairCapture,
    snapshot: &mut ReviewSnapshot,
) -> Result<(), String> {
    augment_snapshot_for_eval_capture_with_git(
        worktree,
        Path::new("git"),
        reviewed_tree,
        capture,
        snapshot,
    )
}

pub(crate) fn augment_snapshot_for_eval_capture_with_git(
    worktree: &Path,
    git: &Path,
    reviewed_tree: Option<&str>,
    capture: &EvalPairCapture,
    snapshot: &mut ReviewSnapshot,
) -> Result<(), String> {
    if capture.schema_version != PAIR_CAPTURE_SCHEMA_VERSION {
        return Err(
            "evaluation pair snapshot augmentation refused: unsupported pair capture schemaVersion"
                .to_owned(),
        );
    }
    if capture.split != ALLOWED_CAPTURE_SPLIT {
        return Err(format!(
            "evaluation pair snapshot augmentation refused: split is outside allowed dev-only scope ('{ALLOWED_CAPTURE_SPLIT}')"
        ));
    }
    if capture.report_id.is_empty() || capture.report_id != snapshot.review_id {
        return Err(
            "evaluation pair snapshot augmentation refused: capture reportId does not match snapshot reviewId"
                .to_owned(),
        );
    }
    if capture.base.is_empty() || capture.base != snapshot.base {
        return Err(
            "evaluation pair snapshot augmentation refused: capture base does not match snapshot base"
                .to_owned(),
        );
    }
    if capture.head.is_empty() || capture.head != snapshot.head {
        return Err(
            "evaluation pair snapshot augmentation refused: capture head does not match snapshot head"
                .to_owned(),
        );
    }

    let tree_oid = verify_reviewed_tree_oid(worktree, git, reviewed_tree)?;
    let git_root = run_git_readonly_with(worktree, git, &["rev-parse", "--show-toplevel"])
        .map(|s| PathBuf::from(s.trim_end_matches(['\r', '\n'])))
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| worktree.to_path_buf());

    let mut seen_raw: BTreeSet<&str> = BTreeSet::new();
    let mut visible_paths: Vec<String> = Vec::new();
    for pair in &capture.accepted_pairs {
        match pair.final_tier.as_str() {
            "fix" | "ask" | "follow_up" => {}
            "withheld" => continue,
            _ => {
                return Err(
                    "evaluation pair snapshot augmentation refused: unrecognized finalTier in pair capture"
                        .to_owned(),
                );
            }
        }
        for raw in [pair.side_a.file.as_str(), pair.side_b.file.as_str()] {
            if !seen_raw.insert(raw) {
                continue;
            }
            let Some(rel) = validate_capture_relative_path(raw) else {
                continue;
            };
            visible_paths.push(rel);
        }
    }

    if visible_paths.is_empty() {
        return Ok(());
    }
    visible_paths.sort();

    let filtered = clean_filtered_paths_at_tree(&git_root, git, &tree_oid, &visible_paths)?;
    let mut unfiltered_paths = Vec::with_capacity(visible_paths.len());
    for rel in visible_paths {
        if filtered.contains(&rel) {
            snapshot.files.remove(&rel);
        } else {
            unfiltered_paths.push(rel);
        }
    }
    if unfiltered_paths.is_empty() {
        return Ok(());
    }

    let blob_oids = ls_tree_regular_blobs(&git_root, git, &tree_oid, &unfiltered_paths)?;
    for rel in &unfiltered_paths {
        if !blob_oids.contains_key(rel) {
            snapshot.files.remove(rel);
        }
    }

    let mut total_bytes: usize = snapshot.files.values().map(|f| f.content.len()).sum();

    for rel in unfiltered_paths {
        if snapshot.files.contains_key(&rel) {
            continue;
        }
        let Some(oid) = blob_oids.get(&rel) else {
            continue;
        };
        if total_bytes >= MAX_TOTAL_FILE_BYTES {
            break;
        }
        let remaining = MAX_TOTAL_FILE_BYTES.saturating_sub(total_bytes).min(MAX_FILE_BYTES);
        if let GitShowResult::Text(snap) = run_git_cat_file_bounded(&git_root, git, oid, remaining)
        {
            total_bytes += snap.content.len();
            snapshot.files.insert(rel, snap);
        }
    }

    Ok(())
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
    run_git_readonly_with(worktree, Path::new("git"), args)
}

fn run_git_readonly_with(worktree: &Path, git: &Path, args: &[&str]) -> Option<String> {
    if !worktree.is_dir() {
        return None;
    }
    let mut command = Vec::with_capacity(args.len() + 1);
    command.push(git.to_string_lossy().into_owned());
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

/// Stream at most `max_bytes + 1` bytes from `git <args...>` so a huge blob
/// in git history is never buffered in full just to truncate it.
fn run_git_bytes_bounded(
    worktree: &Path,
    git: &Path,
    args: &[&str],
    max_bytes: usize,
    check_lookahead_nul: bool,
) -> GitShowResult {
    if max_bytes == 0 || !worktree.is_dir() {
        return GitShowResult::Unavailable;
    }
    let Ok(mut child) = Command::new(git)
        .args(args)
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
        let mut wait = Duration::from_millis(1);
        let exit_ok = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.success(),
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
                Ok(None) => {
                    std::thread::sleep(wait);
                    wait = (wait * 2).min(Duration::from_millis(10));
                }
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
    if check_lookahead_nul && buf.contains(&0) {
        return GitShowResult::Binary;
    }
    if hit_cap {
        buf.truncate(max_bytes);
    }
    match decode_strict_text(&buf, hit_cap) {
        Some(content) => GitShowResult::Text(SnapshotFile { content, truncated: hit_cap }),
        None => GitShowResult::Binary,
    }
}

/// Stream at most `max_bytes + 1` bytes from `git show <spec>` so a huge blob
/// in git history is never buffered in full just to truncate it.
fn run_git_show_bounded(worktree: &Path, spec: &str, max_bytes: usize) -> GitShowResult {
    run_git_bytes_bounded(worktree, Path::new("git"), &["show", spec], max_bytes, false)
}

/// Stream at most `max_bytes + 1` bytes from `git cat-file blob <oid>`.
fn run_git_cat_file_bounded(repo: &Path, git: &Path, oid: &str, max_bytes: usize) -> GitShowResult {
    run_git_bytes_bounded(repo, git, &["cat-file", "blob", oid], max_bytes, true)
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

#[cfg(test)]
mod tests {
    use super::parse_check_attr_complete;

    #[test]
    fn check_attr_parser_requires_complete_matching_responses() {
        let paths = vec!["src/a.rs".to_owned(), "src/b.cfg".to_owned()];

        let ok = parse_check_attr_complete(
            b"src/a.rs\0filter\0unspecified\0src/b.cfg\0filter\0redact\0",
            &paths,
        )
        .unwrap();
        assert!(!ok.contains("src/a.rs"));
        assert!(ok.contains("src/b.cfg"));

        // Empty output, missing trailing NUL, truncated tuple, missing second path,
        // mismatched path, wrong attribute name, and empty value all fail closed.
        for bad in [
            &b""[..],
            b"src/a.rs\0filter\0unspecified\0src/b.cfg\0filter\0redact",
            b"src/a.rs\0filter\0unspecified\0",
            b"src/a.rs\0filter\0unspecified\0src/b.cfg\0filter\0",
            b"src/a.rs\0filter\0unspecified\0src/other.cfg\0filter\0unspecified\0",
            b"src/a.rs\0diff\0unspecified\0src/b.cfg\0filter\0redact\0",
            b"src/a.rs\0filter\0\0src/b.cfg\0filter\0redact\0",
        ] {
            assert!(parse_check_attr_complete(bad, &paths).is_err(), "bad={bad:?}");
        }
    }
}
