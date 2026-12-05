//! Parsing `git diff` patches, building per-hunk and per-line patches for
//! staging, unstaging and discarding, and saving recoverable backup patches
//! before destructive discards.
//!
//! No UI dependency: everything here runs headless and is tested against real
//! `git` repositories.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::VcsError;
use crate::diff::{self, Row, RowKind};
use crate::pr::unified_diff::{parse_diff_git_header, unquote_git_path};

/// Maximum raw patch / working-file byte size loaded for diffing and partial operations (2 MiB).
pub const MAX_PATCH_BYTES: u64 = 2 * 1024 * 1024;

/// Maximum diff lines parsed from a patch before refusing to lay out rows/pairs.
pub const MAX_PATCH_ROWS: usize = 25_000;

/// Maximum number of discard backup patches kept in `discard-backups/`.
pub const MAX_DISCARD_BACKUPS: usize = 50;

/// Maximum age of discard backup patches before pruning (7 days).
pub const MAX_DISCARD_BACKUP_AGE_DAYS: u64 = 7;

/// Maximum age of discard backup patches before pruning (7 days).
pub const MAX_DISCARD_BACKUP_AGE: Duration =
    Duration::from_secs(MAX_DISCARD_BACKUP_AGE_DAYS * 24 * 60 * 60);

/// Human-readable summary of the discard backup retention policy shown in the UI.
pub fn discard_backup_retention_rule() -> String {
    format!(
        "Backups are kept for {MAX_DISCARD_BACKUP_AGE_DAYS} days (up to {MAX_DISCARD_BACKUPS} most recent). Restored backups stay listed until pruned."
    )
}

/// What to do with a hunk or line selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HunkAction {
    /// Apply forward to the index (`git apply --cached`).
    Stage,
    /// Apply in reverse to the index (`git apply --cached --reverse`).
    Unstage,
    /// Save a recoverable backup patch, then apply in reverse to the working
    /// tree (`git apply --reverse`).
    Discard,
}

/// Errors specific to hunk/line staging, unstaging, and discarding.
#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub enum HunkActionError {
    /// The file's diff changed between when it was shown and when the action ran.
    #[error("The file changed since this diff was loaded. Refreshed the diff; please try again.")]
    StaleDiff,
    /// Binary files cannot be staged, unstaged, or discarded partially.
    #[error("Binary files can only be staged, unstaged, or discarded as a whole file.")]
    BinaryFile,
    /// Non-UTF-8 files cannot be safely staged, unstaged, or discarded partially.
    #[error("Non-UTF-8 files can only be staged, unstaged, or discarded as a whole file.")]
    NonUtf8File,
    /// Conflicted (unmerged) files must be resolved before partial staging/discarding.
    #[error("Resolve merge conflicts in this file before staging or discarding hunks.")]
    MergeConflict,
    /// File requires whole-file staging/discarding (e.g. Git clean filter or
    /// working-tree-encoding on an untracked file).
    #[error("{0}")]
    WholeFileOnly(String),
    /// Any other Git, validation, or I/O failure.
    #[error("{0}")]
    Vcs(#[from] VcsError),
}

/// How to restore a saved discard backup patch back to its original worktree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestoreTarget {
    /// Local worktree directory path.
    Local(String),
    /// Remote SSH host with a verified SSH target (`user@host` or `user@host:port`)
    /// from herdr-core (never the local herdr-core alias), optional originating
    /// `herdr-core` machine `id`, plus the remote worktree path.
    Ssh { target: String, remote_root: String, machine_id: Option<String> },
    /// Remote herdr-core machine reached through a non-SSH transport (`via`
    /// command) or whose SSH target could not be verified.
    HerdrMachine { machine: String, remote_root: String, machine_id: Option<String> },
}

impl RestoreTarget {
    /// The originating herdr-core `core.id` when this target is a remote machine.
    pub fn machine_id(&self) -> Option<&str> {
        match self {
            Self::Local(_) => None,
            Self::Ssh { machine_id, .. } | Self::HerdrMachine { machine_id, .. } => {
                machine_id.as_deref().filter(|id| !id.is_empty())
            }
        }
    }
}

/// Git attribute flags evaluated for an untracked working-tree file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UntrackedPatchOptions {
    /// True when `.gitattributes` sets `-diff` (or `binary`).
    pub force_binary: bool,
    /// True when Git normalizes CRLF -> LF into the index on `git add`
    /// (`text`, `text=auto`, `eol=lf`/`crlf`, `crlf`, or `core.autocrlf`).
    pub clean_eol_lf: bool,
    /// Present when `.gitattributes` configures a `filter` or
    /// `working-tree-encoding` whose clean conversion cannot be bypassed.
    pub whole_file_only_reason: Option<String>,
}

impl HunkActionError {
    pub fn vcs(message: impl Into<String>) -> Self {
        Self::Vcs(VcsError::new(message))
    }
}

/// Kind of line inside a unified diff content hunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatchLineKind {
    Context,
    Added,
    Removed,
}

/// One line inside a parsed git diff content hunk, preserving exact raw line
/// content (including any trailing `\r` on CRLF files) and EOF-newline state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PatchLine {
    pub kind: PatchLineKind,
    /// 1-based line number on the old side (present for Context and Removed).
    pub old_line: Option<usize>,
    /// 1-based line number on the new side (present for Context and Added).
    pub new_line: Option<usize>,
    /// Line text without the trailing `\n`, with any trailing `\r` preserved.
    pub raw_text: String,
    /// False if git emitted `\ No newline at end of file` after this line.
    pub has_newline: bool,
}

impl PatchLine {
    /// Display text with any trailing `\r` stripped for the diff viewer.
    pub fn display_text(&self) -> &str {
        self.raw_text.strip_suffix('\r').unwrap_or(&self.raw_text)
    }
}

/// One actionable hunk in a file's diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PatchHunkKind {
    /// Standard unified diff content hunk (`@@ -a,b +c,d @@ ...`).
    Content {
        header: String,
        old_start: usize,
        old_count: usize,
        new_start: usize,
        new_count: usize,
        lines: Vec<PatchLine>,
    },
    /// File permission mode change (`old mode` -> `new mode`).
    ModeChange { old_mode: String, new_mode: String },
    /// Pure rename with no content hunks.
    Rename { old_path: String, new_path: String },
    /// Added or deleted empty (0-byte) file.
    EmptyFile { deleted: bool, mode: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PatchHunk {
    pub index: usize,
    pub kind: PatchHunkKind,
}

impl PatchHunk {
    /// Text shown in the diff viewer's hunk header bar.
    pub fn header_label(&self) -> String {
        match &self.kind {
            PatchHunkKind::Content { header, .. } => header.clone(),
            PatchHunkKind::ModeChange { old_mode, new_mode } => {
                format!("Mode change: {old_mode} → {new_mode}")
            }
            PatchHunkKind::Rename { old_path, new_path } => {
                format!("Renamed: {old_path} → {new_path}")
            }
            PatchHunkKind::EmptyFile { deleted: true, mode } => {
                format!("Deleted empty file ({mode})")
            }
            PatchHunkKind::EmptyFile { deleted: false, mode } => {
                format!("New empty file ({mode})")
            }
        }
    }

    /// How many `(added, removed)` lines this hunk (or the chosen line indices
    /// within it) changes.
    pub fn change_counts(&self, selected_lines: Option<&BTreeSet<usize>>) -> (usize, usize) {
        let PatchHunkKind::Content { lines, .. } = &self.kind else {
            return (0, 0);
        };
        let mut added = 0usize;
        let mut removed = 0usize;
        for (idx, line) in lines.iter().enumerate() {
            if selected_lines.is_some_and(|set| !set.contains(&idx)) {
                continue;
            }
            match line.kind {
                PatchLineKind::Added => added += 1,
                PatchLineKind::Removed => removed += 1,
                PatchLineKind::Context => {}
            }
        }
        (added, removed)
    }

    /// Whether this hunk supports per-line selection.
    pub fn is_content(&self) -> bool {
        matches!(self.kind, PatchHunkKind::Content { .. })
    }
}

/// Complete parsed diff for one file as git reported it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedFilePatch {
    pub path: String,
    pub old_path: Option<String>,
    pub is_new_file: bool,
    /// True when the file is currently untracked (not yet in the index), so
    /// staging creates the index entry atomically with `new file mode` in a
    /// single `git apply --cached` call.
    pub is_untracked: bool,
    pub is_deleted_file: bool,
    pub is_renamed: bool,
    pub is_binary: bool,
    pub is_non_utf8: bool,
    pub is_conflict: bool,
    /// True when an untracked file's `.gitattributes` / `core.autocrlf` clean
    /// conversion normalizes CRLF -> LF on `git add`.
    pub clean_eol_lf: bool,
    /// Present when partial operations are refused for this file (e.g. a Git
    /// clean filter or `working-tree-encoding` on an untracked file).
    pub whole_file_only_reason: Option<String>,
    pub file_mode: Option<String>,
    /// Raw POSIX permission bits (`st_mode & 0o777`) of an untracked file on Unix
    /// so wholly discarding it can restore private permissions (e.g. `0600`).
    pub untracked_unix_mode: Option<u32>,
    /// Owning POSIX group ID (`st_gid`) of an untracked file on Unix so
    /// group-scoped private files (e.g. `0640`) restore to their original group.
    pub untracked_unix_gid: Option<u32>,
    /// Verified permanent herdr-core machine ID when this patch was loaded from
    /// an SSH host, threaded immutably into discard requests so an alias rebind
    /// cannot discard another host's matching diff.
    pub source_machine_id: Option<String>,
    pub old_mode: Option<String>,
    pub new_mode: Option<String>,
    pub hunks: Vec<PatchHunk>,
    /// SHA-256 hex digest of the raw `git diff` section (or untracked file
    /// bytes + mode) for this file.
    pub fingerprint: String,
}

impl ParsedFilePatch {
    pub fn content_hunk_count(&self) -> usize {
        self.hunks.iter().filter(|h| h.is_content()).count()
    }
}

/// Metadata linking each row produced by [`to_diff_rows`] back to its hunk and
/// line index inside [`ParsedFilePatch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatchRowMeta {
    HunkHeader {
        hunk_index: usize,
    },
    Line {
        hunk_index: usize,
        line_index: usize,
        selectable: bool,
        /// Present on the first row of a hunk that starts at line 1 (so no
        /// separate gap row was inserted ahead of it). The UI renders that
        /// hunk's header bar directly above this row.
        header_before: Option<usize>,
    },
    EofNote {
        hunk_index: usize,
    },
}

/// Metadata linking each split-mode pair back to its hunk and per-side line
/// indices inside [`ParsedFilePatch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitRowMeta {
    HunkHeader {
        hunk_index: usize,
    },
    Pair {
        hunk_index: usize,
        left_line: Option<(usize, bool)>,
        right_line: Option<(usize, bool)>,
        header_before: Option<usize>,
    },
    EofNote {
        hunk_index: usize,
    },
}

/// A ready-to-apply patch built by [`build_patch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltPatch {
    /// Raw UTF-8/byte patch to pipe to `git apply` (and save as discard backup).
    pub bytes: Vec<u8>,
    /// Number of added lines affected by this patch.
    pub added: usize,
    /// Number of removed lines affected by this patch.
    pub removed: usize,
    /// True when applying this patch in reverse removes a whole untracked file
    /// (i.e. `new file mode` patch covering the entire file).
    pub removes_whole_untracked_file: bool,
}

/// Validate that a repository-relative path contains only normal relative
/// components (no leading `/`, no `..`, no NUL bytes).
pub fn validate_relative_path(path: &str) -> Result<(), VcsError> {
    if path.is_empty() || path.contains('\0') {
        return Err(VcsError::new("Invalid empty file path."));
    }
    let mut has_normal = false;
    for component in Path::new(path).components() {
        match component {
            Component::Normal(_) => has_normal = true,
            _ => {
                return Err(VcsError::new(format!(
                    "Refusing path outside repository root: {path}"
                )));
            }
        }
    }
    if !has_normal {
        return Err(VcsError::new("Invalid empty file path."));
    }
    Ok(())
}

/// SHA-256 hex digest of raw bytes, used for stale-diff fingerprints.
/// Compute a canonical SHA-256 digest binding the security-relevant discard
/// backup fields — worktree, originating remote `Machine-Id`, `Original-Mode`,
/// and exact patch body — while excluding only mutable bookkeeping such as
/// `Restored-At`. Any tamper of host identity, permissions, worktree, or patch
/// bytes invalidates this digest immediately.
pub fn compute_discard_backup_digest(
    worktree: &str,
    machine_id: Option<&str>,
    original_mode: Option<u32>,
    original_gid: Option<u32>,
    patch_body: &[u8],
) -> String {
    let mut hasher = Sha256::new();
    let feed = |hasher: &mut Sha256, tag: &[u8], data: &[u8]| {
        hasher.update(tag);
        hasher.update((data.len() as u64).to_be_bytes());
        hasher.update(data);
    };
    feed(&mut hasher, b"wt:", worktree.as_bytes());
    feed(&mut hasher, b"mid:", machine_id.unwrap_or("").as_bytes());
    let mode_str = original_mode.map(|m| format!("{:04o}", m & 0o777)).unwrap_or_default();
    feed(&mut hasher, b"mode:", mode_str.as_bytes());
    let gid_str = original_gid.map(|g| g.to_string()).unwrap_or_default();
    feed(&mut hasher, b"gid:", gid_str.as_bytes());
    feed(&mut hasher, b"body:", patch_body);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Format a path with its `a/` or `b/` prefix for `diff --git`, `---`, or `+++`
/// headers so `git apply` resolves paths containing spaces, tabs, quotes,
/// backslashes, brackets, or Unicode identically to git's own diff output.
pub fn format_patch_path(prefix: &str, path: &str, for_marker: bool) -> String {
    let full = format!("{prefix}{path}");
    let needs_quoting = full.bytes().any(|b| b < 0x20 || b == 0x7f || b == b'"' || b == b'\\');
    if needs_quoting {
        let mut out = String::with_capacity(full.len() + 4);
        out.push('"');
        for byte in full.bytes() {
            match byte {
                b'\t' => out.push_str("\\t"),
                b'\n' => out.push_str("\\n"),
                b'\r' => out.push_str("\\r"),
                b'"' => out.push_str("\\\""),
                b'\\' => out.push_str("\\\\"),
                b if !(0x20..0x7f).contains(&b) => {
                    use std::fmt::Write as _;
                    let _ = write!(&mut out, "\\{b:03o}");
                }
                b => out.push(b as char),
            }
        }
        out.push('"');
        return out;
    }
    if for_marker && full.contains(' ') { format!("{full}\t") } else { full }
}

/// Format a raw path (without `a/` or `b/` prefix) for `rename from` / `rename to`.
fn format_rename_path(path: &str) -> String {
    format_patch_path("", path, false)
}

/// Parse `@@ -old_start[,old_count] +new_start[,new_count] @@...`.
fn parse_hunk_header(line: &str) -> Option<(usize, usize, usize, usize)> {
    let rest = line.strip_prefix("@@ -")?;
    let (ranges, _) = rest.split_once(" @@")?;
    let (old_part, new_part) = ranges.split_once(" +")?;
    let parse_pair = |spec: &str| -> Option<(usize, usize)> {
        match spec.split_once(',') {
            Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
            None => Some((spec.parse().ok()?, 1)),
        }
    };
    let (old_start, old_count) = parse_pair(old_part)?;
    let (new_start, new_count) = parse_pair(new_part)?;
    Some((old_start, old_count, new_start, new_count))
}

/// Split a possibly multi-file `git diff` output into raw per-file sections
/// starting at each top-level `diff --git ` line.
fn split_diff_sections(raw_diff: &str) -> Vec<&str> {
    let mut starts = Vec::new();
    let mut offset = 0usize;
    let mut in_hunk = false;
    for chunk in raw_diff.split_inclusive('\n') {
        let line = chunk.strip_suffix('\n').unwrap_or(chunk);
        if line.starts_with("diff --git ") {
            starts.push(offset);
            in_hunk = false;
        } else if !in_hunk && line.starts_with("@@ -") {
            in_hunk = true;
        }
        offset += chunk.len();
    }
    if starts.is_empty() {
        return Vec::new();
    }
    let mut sections = Vec::with_capacity(starts.len());
    for (idx, &start) in starts.iter().enumerate() {
        let end = starts.get(idx + 1).copied().unwrap_or(raw_diff.len());
        sections.push(&raw_diff[start..end]);
    }
    sections
}

/// Extract the `(old_path, new_path, is_deleted)` of a raw diff section so we
/// can pick the exact file when multiple pathspecs were passed (e.g. renames).
fn section_paths(section: &str) -> (Option<String>, Option<String>, bool) {
    let mut old_path = None;
    let mut new_path = None;
    let mut is_deleted = false;
    for raw_line in section.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.starts_with("@@ -") {
            break;
        }
        if line.starts_with("diff --git ") {
            if let Some((old, new)) = parse_diff_git_header(line) {
                old_path = Some(old);
                new_path = Some(new);
            }
        } else if line.starts_with("deleted file mode ") {
            is_deleted = true;
        } else if let Some(from) = line.strip_prefix("rename from ") {
            old_path = Some(unquote_git_path(from));
        } else if let Some(to) = line.strip_prefix("rename to ") {
            new_path = Some(unquote_git_path(to));
        }
    }
    (old_path, new_path, is_deleted)
}

/// Construct a [`ParsedFilePatch`] for an untracked file directly from its
/// safely read raw bytes, POSIX mode (`"100644"` or `"100755"`), and evaluated
/// Git attributes, without shelling out to `git diff --no-index` against an
/// unchecked working path.
pub fn build_untracked_file_patch(
    path: &str,
    bytes: &[u8],
    mode: &str,
    opts: &UntrackedPatchOptions,
) -> Result<ParsedFilePatch, VcsError> {
    build_untracked_file_patch_with_unix_mode(path, bytes, mode, None, opts)
}

/// Variant of [`build_untracked_file_patch`] that also records the file's raw
/// POSIX mode (`st_mode & 0o777`) so wholly discarding an untracked file can
/// restore non-Git permissions such as `0600`.
pub fn build_untracked_file_patch_with_unix_mode(
    path: &str,
    bytes: &[u8],
    mode: &str,
    unix_mode: Option<u32>,
    opts: &UntrackedPatchOptions,
) -> Result<ParsedFilePatch, VcsError> {
    let unix_mode = unix_mode.map(|m| m & 0o777);
    let mut fp_hasher = Sha256::new();
    fp_hasher.update(b"untracked\0");
    fp_hasher.update(mode.as_bytes());
    fp_hasher.update(b"\0");
    if let Some(m) = unix_mode {
        fp_hasher.update(format!("{m:04o}").as_bytes());
    }
    fp_hasher.update(b"\0");
    fp_hasher.update(if opts.force_binary { b"1" } else { b"0" });
    fp_hasher.update(if opts.clean_eol_lf { b"1" } else { b"0" });
    if let Some(reason) = &opts.whole_file_only_reason {
        fp_hasher.update(reason.as_bytes());
    }
    fp_hasher.update(b"\0");
    fp_hasher.update(bytes);
    let digest = fp_hasher.finalize();
    let mut fingerprint = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut fingerprint, "{byte:02x}");
    }

    // Respect `-diff` / `binary` in `.gitattributes`, and treat any file
    // containing a NUL byte as binary.
    let is_binary = opts.force_binary || bytes.contains(&0);
    if is_binary {
        return Ok(ParsedFilePatch {
            path: path.to_owned(),
            old_path: None,
            is_new_file: true,
            is_untracked: true,
            is_deleted_file: false,
            is_renamed: false,
            is_binary: true,
            is_non_utf8: false,
            is_conflict: false,
            clean_eol_lf: false,
            whole_file_only_reason: None,
            file_mode: Some(mode.to_owned()),
            untracked_unix_mode: unix_mode,
            untracked_unix_gid: None,
            source_machine_id: None,
            old_mode: None,
            new_mode: None,
            hunks: Vec::new(),
            fingerprint,
        });
    }

    if let Some(reason) = &opts.whole_file_only_reason {
        return Ok(ParsedFilePatch {
            path: path.to_owned(),
            old_path: None,
            is_new_file: true,
            is_untracked: true,
            is_deleted_file: false,
            is_renamed: false,
            is_binary: false,
            is_non_utf8: false,
            is_conflict: false,
            clean_eol_lf: opts.clean_eol_lf,
            whole_file_only_reason: Some(reason.clone()),
            file_mode: Some(mode.to_owned()),
            untracked_unix_mode: unix_mode,
            untracked_unix_gid: None,
            source_machine_id: None,
            old_mode: None,
            new_mode: None,
            hunks: Vec::new(),
            fingerprint,
        });
    }

    let Ok(text) = std::str::from_utf8(bytes) else {
        return Ok(ParsedFilePatch {
            path: path.to_owned(),
            old_path: None,
            is_new_file: true,
            is_untracked: true,
            is_deleted_file: false,
            is_renamed: false,
            is_binary: false,
            is_non_utf8: true,
            is_conflict: false,
            clean_eol_lf: false,
            whole_file_only_reason: None,
            file_mode: Some(mode.to_owned()),
            untracked_unix_mode: unix_mode,
            untracked_unix_gid: None,
            source_machine_id: None,
            old_mode: None,
            new_mode: None,
            hunks: Vec::new(),
            fingerprint,
        });
    };

    if text.is_empty() {
        return Ok(ParsedFilePatch {
            path: path.to_owned(),
            old_path: None,
            is_new_file: true,
            is_untracked: true,
            is_deleted_file: false,
            is_renamed: false,
            is_binary: false,
            is_non_utf8: false,
            is_conflict: false,
            clean_eol_lf: opts.clean_eol_lf,
            whole_file_only_reason: None,
            file_mode: Some(mode.to_owned()),
            untracked_unix_mode: unix_mode,
            untracked_unix_gid: None,
            source_machine_id: None,
            old_mode: None,
            new_mode: None,
            hunks: vec![PatchHunk {
                index: 0,
                kind: PatchHunkKind::EmptyFile { deleted: false, mode: mode.to_owned() },
            }],
            fingerprint,
        });
    }

    let mut lines: Vec<PatchLine> = Vec::new();
    for (new_no, chunk) in (1usize..).zip(text.split_inclusive('\n')) {
        if lines.len() >= MAX_PATCH_ROWS {
            return Err(VcsError::new(format!(
                "Diff is too large to display (exceeds {MAX_PATCH_ROWS} lines)."
            )));
        }
        let (raw_text, has_newline) = match chunk.strip_suffix('\n') {
            Some(stripped) => (stripped, true),
            None => (chunk, false),
        };
        lines.push(PatchLine {
            kind: PatchLineKind::Added,
            old_line: None,
            new_line: Some(new_no),
            raw_text: raw_text.to_owned(),
            has_newline,
        });
    }
    let count = lines.len();
    let header = format!("@@ -0,0 +1,{count} @@");
    Ok(ParsedFilePatch {
        path: path.to_owned(),
        old_path: None,
        is_new_file: true,
        is_untracked: true,
        is_deleted_file: false,
        is_renamed: false,
        is_binary: false,
        is_non_utf8: false,
        is_conflict: false,
        clean_eol_lf: opts.clean_eol_lf,
        whole_file_only_reason: None,
        file_mode: Some(mode.to_owned()),
        untracked_unix_mode: unix_mode,
        untracked_unix_gid: None,
        source_machine_id: None,
        old_mode: None,
        new_mode: None,
        hunks: vec![PatchHunk {
            index: 0,
            kind: PatchHunkKind::Content {
                header,
                old_start: 0,
                old_count: 0,
                new_start: 1,
                new_count: count,
                lines,
            },
        }],
        fingerprint,
    })
}

/// Parse raw `git diff` bytes for `target_path` without lossy UTF-8 decoding,
/// refusing non-UTF-8 diffs cleanly and enforcing [`MAX_PATCH_ROWS`].
pub fn parse_file_patch_bytes(
    raw_bytes: &[u8],
    target_path: &str,
) -> Result<ParsedFilePatch, VcsError> {
    let Ok(raw_diff) = std::str::from_utf8(raw_bytes) else {
        return Ok(ParsedFilePatch {
            path: target_path.to_owned(),
            old_path: None,
            is_new_file: false,
            is_untracked: false,
            is_deleted_file: false,
            is_renamed: false,
            is_binary: false,
            is_non_utf8: true,
            is_conflict: false,
            clean_eol_lf: false,
            whole_file_only_reason: None,
            file_mode: None,
            untracked_unix_mode: None,
            untracked_unix_gid: None,
            source_machine_id: None,
            old_mode: None,
            new_mode: None,
            hunks: Vec::new(),
            fingerprint: sha256_hex(raw_bytes),
        });
    };
    parse_file_patch_checked(raw_diff, target_path)
}

/// Parse git's diff output for `target_path` into a structured [`ParsedFilePatch`],
/// enforcing [`MAX_PATCH_ROWS`] and flagging merge conflicts (`diff --cc`).
pub fn parse_file_patch_checked(
    raw_diff: &str,
    target_path: &str,
) -> Result<ParsedFilePatch, VcsError> {
    if raw_diff.starts_with("diff --cc ")
        || raw_diff.starts_with("diff --combined ")
        || raw_diff.contains("\ndiff --cc ")
        || raw_diff.contains("\ndiff --combined ")
    {
        return Ok(ParsedFilePatch {
            path: target_path.to_owned(),
            old_path: None,
            is_new_file: false,
            is_untracked: false,
            is_deleted_file: false,
            is_renamed: false,
            is_binary: false,
            is_non_utf8: false,
            is_conflict: true,
            clean_eol_lf: false,
            whole_file_only_reason: None,
            file_mode: None,
            untracked_unix_mode: None,
            untracked_unix_gid: None,
            source_machine_id: None,
            old_mode: None,
            new_mode: None,
            hunks: Vec::new(),
            fingerprint: sha256_hex(raw_diff.as_bytes()),
        });
    }

    let sections = split_diff_sections(raw_diff);
    // Require an exact match for `target_path` — never fall back to an
    // unrelated single section (for instance, when a stale rename `A -> B`
    // query returns an independent modification to `A`).
    let matched = sections.iter().copied().find(|section| {
        let (old, new, deleted) = section_paths(section);
        if deleted {
            old.as_deref() == Some(target_path) || new.as_deref() == Some(target_path)
        } else {
            new.as_deref() == Some(target_path)
        }
    });

    let Some(section) = matched else {
        return Ok(ParsedFilePatch {
            path: target_path.to_owned(),
            old_path: None,
            is_new_file: false,
            is_untracked: false,
            is_deleted_file: false,
            is_renamed: false,
            is_binary: false,
            is_non_utf8: false,
            is_conflict: false,
            clean_eol_lf: false,
            whole_file_only_reason: None,
            file_mode: None,
            untracked_unix_mode: None,
            untracked_unix_gid: None,
            source_machine_id: None,
            old_mode: None,
            new_mode: None,
            hunks: Vec::new(),
            fingerprint: sha256_hex(raw_diff.as_bytes()),
        });
    };

    let fingerprint = sha256_hex(section.as_bytes());
    let mut path = target_path.to_owned();
    let mut old_path: Option<String> = None;
    let mut is_new_file = false;
    let mut is_deleted_file = false;
    let mut is_renamed = false;
    let mut is_binary = false;
    let mut file_mode: Option<String> = None;
    let mut old_mode: Option<String> = None;
    let mut new_mode: Option<String> = None;

    let mut content_hunks: Vec<PatchHunkKind> = Vec::new();
    let mut in_hunk = false;
    let mut old_no = 0usize;
    let mut new_no = 0usize;
    let mut total_rows = 0usize;

    let mut lines: Vec<&str> = section.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }

    for raw_line in lines {
        if !in_hunk {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            if line.starts_with("diff --git ") {
                if let Some((old, new)) = parse_diff_git_header(line) {
                    if old != new {
                        old_path = Some(old);
                    }
                    path = new;
                }
            } else if let Some(mode) = line.strip_prefix("new file mode ") {
                is_new_file = true;
                file_mode = Some(mode.trim().to_owned());
            } else if let Some(mode) = line.strip_prefix("deleted file mode ") {
                is_deleted_file = true;
                file_mode = Some(mode.trim().to_owned());
            } else if let Some(mode) = line.strip_prefix("old mode ") {
                old_mode = Some(mode.trim().to_owned());
            } else if let Some(mode) = line.strip_prefix("new mode ") {
                new_mode = Some(mode.trim().to_owned());
            } else if let Some(rest) = line.strip_prefix("index ") {
                // `index <hash>..<hash> 100644`
                if let Some(mode) = rest.split_whitespace().nth(1)
                    && file_mode.is_none()
                {
                    file_mode = Some(mode.to_owned());
                }
            } else if let Some(from) = line.strip_prefix("rename from ") {
                is_renamed = true;
                old_path = Some(unquote_git_path(from));
            } else if let Some(to) = line.strip_prefix("rename to ") {
                is_renamed = true;
                path = unquote_git_path(to);
            } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
                is_binary = true;
            } else if let Some((os, oc, ns, nc)) = parse_hunk_header(line) {
                in_hunk = true;
                old_no = os;
                new_no = ns;
                content_hunks.push(PatchHunkKind::Content {
                    header: line.to_owned(),
                    old_start: os,
                    old_count: oc,
                    new_start: ns,
                    new_count: nc,
                    lines: Vec::new(),
                });
            }
            continue;
        }

        // Inside a hunk: check if a new hunk header starts.
        if raw_line.starts_with("@@ -") {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            if let Some((os, oc, ns, nc)) = parse_hunk_header(line) {
                old_no = os;
                new_no = ns;
                content_hunks.push(PatchHunkKind::Content {
                    header: line.to_owned(),
                    old_start: os,
                    old_count: oc,
                    new_start: ns,
                    new_count: nc,
                    lines: Vec::new(),
                });
                continue;
            }
        }

        let Some(PatchHunkKind::Content { lines: hunk_lines, .. }) = content_hunks.last_mut()
        else {
            continue;
        };

        if raw_line.starts_with('\\') {
            // `\ No newline at end of file` applies to the immediately preceding line.
            if let Some(last) = hunk_lines.last_mut() {
                last.has_newline = false;
            }
        } else {
            total_rows += 1;
            if total_rows > MAX_PATCH_ROWS {
                return Err(VcsError::new(format!(
                    "Diff is too large to display (exceeds {MAX_PATCH_ROWS} lines)."
                )));
            }
            if let Some(rest) = raw_line.strip_prefix('+') {
                hunk_lines.push(PatchLine {
                    kind: PatchLineKind::Added,
                    old_line: None,
                    new_line: Some(new_no),
                    raw_text: rest.to_owned(),
                    has_newline: true,
                });
                new_no = new_no.saturating_add(1);
            } else if let Some(rest) = raw_line.strip_prefix('-') {
                hunk_lines.push(PatchLine {
                    kind: PatchLineKind::Removed,
                    old_line: Some(old_no),
                    new_line: None,
                    raw_text: rest.to_owned(),
                    has_newline: true,
                });
                old_no = old_no.saturating_add(1);
            } else {
                let rest = raw_line.strip_prefix(' ').unwrap_or(raw_line);
                hunk_lines.push(PatchLine {
                    kind: PatchLineKind::Context,
                    old_line: Some(old_no),
                    new_line: Some(new_no),
                    raw_text: rest.to_owned(),
                    has_newline: true,
                });
                old_no = old_no.saturating_add(1);
                new_no = new_no.saturating_add(1);
            }
        }
    }

    if is_deleted_file && let Some(old) = old_path.clone() {
        path = old;
    }
    if !is_renamed && old_path.as_deref() == Some(path.as_str()) {
        old_path = None;
    }

    let mut hunks: Vec<PatchHunk> = Vec::new();
    if !is_binary {
        if let (Some(om), Some(nm)) = (&old_mode, &new_mode)
            && om != nm
        {
            hunks.push(PatchHunk {
                index: hunks.len(),
                kind: PatchHunkKind::ModeChange { old_mode: om.clone(), new_mode: nm.clone() },
            });
        }
        for kind in content_hunks {
            hunks.push(PatchHunk { index: hunks.len(), kind });
        }
        if hunks.is_empty() && is_renamed {
            if let Some(old) = old_path.clone() {
                hunks.push(PatchHunk {
                    index: 0,
                    kind: PatchHunkKind::Rename { old_path: old, new_path: path.clone() },
                });
            }
        } else if hunks.is_empty() && (is_new_file || is_deleted_file) {
            hunks.push(PatchHunk {
                index: 0,
                kind: PatchHunkKind::EmptyFile {
                    deleted: is_deleted_file,
                    mode: file_mode.clone().unwrap_or_else(|| "100644".to_owned()),
                },
            });
        }
    }

    Ok(ParsedFilePatch {
        path,
        old_path,
        is_new_file,
        is_untracked: false,
        is_deleted_file,
        is_renamed,
        is_binary,
        is_non_utf8: false,
        is_conflict: false,
        clean_eol_lf: false,
        whole_file_only_reason: None,
        file_mode,
        untracked_unix_mode: None,
        untracked_unix_gid: None,
        source_machine_id: None,
        old_mode,
        new_mode,
        hunks,
        fingerprint,
    })
}

/// Convenience wrapper for tests / empty diffs.
pub fn parse_file_patch(raw_diff: &str, target_path: &str) -> ParsedFilePatch {
    parse_file_patch_checked(raw_diff, target_path).unwrap_or_else(|_| ParsedFilePatch {
        path: target_path.to_owned(),
        old_path: None,
        is_new_file: false,
        is_untracked: false,
        is_deleted_file: false,
        is_renamed: false,
        is_binary: false,
        is_non_utf8: false,
        is_conflict: false,
        clean_eol_lf: false,
        whole_file_only_reason: None,
        file_mode: None,
        untracked_unix_mode: None,
        untracked_unix_gid: None,
        source_machine_id: None,
        old_mode: None,
        new_mode: None,
        hunks: Vec::new(),
        fingerprint: sha256_hex(raw_diff.as_bytes()),
    })
}

/// Convert a [`ParsedFilePatch`] into diff viewer [`Row`]s (with word-level
/// marks populated) and parallel [`PatchRowMeta`] entries mapping every row
/// back to its hunk and line index.
///
/// When the first hunk is a content hunk starting at line 1, no separate
/// leading gap row is inserted (keeping row indices aligned with
/// `diff::unified`); instead, row 0 carries `header_before: Some(0)` so the
/// viewer renders the hunk header bar directly above it.
pub fn to_diff_rows(patch: &ParsedFilePatch) -> (Vec<Row>, Vec<PatchRowMeta>) {
    if patch.is_binary
        || patch.is_non_utf8
        || patch.is_conflict
        || patch.whole_file_only_reason.is_some()
        || patch.hunks.is_empty()
    {
        return (Vec::new(), Vec::new());
    }
    let mut rows = Vec::new();
    let mut meta = Vec::new();
    for hunk in &patch.hunks {
        match &hunk.kind {
            PatchHunkKind::Content { old_start, new_start, lines, .. } => {
                let starts_at_top = *old_start <= 1 && *new_start <= 1;
                let emit_gap_row = !rows.is_empty() || !starts_at_top || lines.is_empty();
                if emit_gap_row {
                    rows.push(Row {
                        kind: RowKind::Gap,
                        old_line: None,
                        new_line: None,
                        text: hunk.header_label(),
                        marks: Vec::new(),
                    });
                    meta.push(PatchRowMeta::HunkHeader { hunk_index: hunk.index });
                }
                for (line_index, line) in lines.iter().enumerate() {
                    let kind = match line.kind {
                        PatchLineKind::Context => RowKind::Context,
                        PatchLineKind::Added => RowKind::Added,
                        PatchLineKind::Removed => RowKind::Removed,
                    };
                    rows.push(Row {
                        kind,
                        old_line: line.old_line,
                        new_line: line.new_line,
                        text: line.display_text().to_owned(),
                        marks: Vec::new(),
                    });
                    meta.push(PatchRowMeta::Line {
                        hunk_index: hunk.index,
                        line_index,
                        selectable: line.kind != PatchLineKind::Context,
                        header_before: (!emit_gap_row && line_index == 0).then_some(hunk.index),
                    });
                    if !line.has_newline {
                        rows.push(Row {
                            kind: RowKind::Gap,
                            old_line: None,
                            new_line: None,
                            text: "\\ No newline at end of file".to_owned(),
                            marks: Vec::new(),
                        });
                        meta.push(PatchRowMeta::EofNote { hunk_index: hunk.index });
                    }
                }
            }
            PatchHunkKind::ModeChange { .. }
            | PatchHunkKind::Rename { .. }
            | PatchHunkKind::EmptyFile { .. } => {
                rows.push(Row {
                    kind: RowKind::Gap,
                    old_line: None,
                    new_line: None,
                    text: hunk.header_label(),
                    marks: Vec::new(),
                });
                meta.push(PatchRowMeta::HunkHeader { hunk_index: hunk.index });
            }
        }
    }
    diff::mark_words(&mut rows);
    (rows, meta)
}

/// Derive split-mode pair metadata from `row_meta` and [`diff::side_by_side_indexed`].
pub fn split_row_meta(
    row_meta: &[PatchRowMeta],
    pair_indices: &[(Option<usize>, Option<usize>)],
) -> Vec<SplitRowMeta> {
    let leading_header = row_meta.first().and_then(|meta| match meta {
        PatchRowMeta::Line { header_before, .. } => *header_before,
        _ => None,
    });
    pair_indices
        .iter()
        .enumerate()
        .map(|(pair_ix, &(left_ix, right_ix))| {
            let left_meta = left_ix.and_then(|i| row_meta.get(i).copied());
            let right_meta = right_ix.and_then(|i| row_meta.get(i).copied());
            match (left_meta, right_meta) {
                (Some(PatchRowMeta::HunkHeader { hunk_index }), _)
                | (_, Some(PatchRowMeta::HunkHeader { hunk_index })) => {
                    SplitRowMeta::HunkHeader { hunk_index }
                }
                (Some(PatchRowMeta::EofNote { hunk_index }), _)
                | (_, Some(PatchRowMeta::EofNote { hunk_index })) => {
                    SplitRowMeta::EofNote { hunk_index }
                }
                _ => {
                    let mut hunk_index = 0usize;
                    let left_line = match left_meta {
                        Some(PatchRowMeta::Line {
                            hunk_index: h, line_index, selectable, ..
                        }) => {
                            hunk_index = h;
                            Some((line_index, selectable))
                        }
                        _ => None,
                    };
                    let right_line = match right_meta {
                        Some(PatchRowMeta::Line {
                            hunk_index: h, line_index, selectable, ..
                        }) => {
                            hunk_index = h;
                            Some((line_index, selectable))
                        }
                        _ => None,
                    };
                    let header_before = (pair_ix == 0).then_some(leading_header).flatten();
                    SplitRowMeta::Pair { hunk_index, left_line, right_line, header_before }
                }
            }
        })
        .collect()
}

#[derive(Clone, Debug)]
struct EmittedLine<'a> {
    prefix: char,
    raw_text: &'a str,
    has_newline: bool,
}

/// Build an exact unified patch for a single hunk (or selected lines inside it)
/// ready to pipe to `git apply`.
///
/// - For `HunkAction::Stage`, the patch is applied forward to the index
///   (`git apply --cached`): unselected additions are dropped and unselected
///   removals become context.
/// - For `HunkAction::Unstage` and `HunkAction::Discard`, the patch is applied
///   with `--reverse` against the modified side (index or working tree):
///   unselected removals are dropped and unselected additions become context.
///   The same bytes also serve as the recoverable discard backup (applied
///   forward with `git apply` to put discarded changes back).
pub fn build_patch(
    patch: &ParsedFilePatch,
    hunk_index: usize,
    selected_lines: Option<&BTreeSet<usize>>,
    action: HunkAction,
) -> Result<BuiltPatch, HunkActionError> {
    if patch.is_binary {
        return Err(HunkActionError::BinaryFile);
    }
    if patch.is_non_utf8 {
        return Err(HunkActionError::NonUtf8File);
    }
    if patch.is_conflict {
        return Err(HunkActionError::MergeConflict);
    }
    if let Some(reason) = &patch.whole_file_only_reason {
        return Err(HunkActionError::WholeFileOnly(reason.clone()));
    }
    let Some(hunk) = patch.hunks.get(hunk_index) else {
        return Err(HunkActionError::vcs("Selected hunk no longer exists."));
    };

    let a_path = format_patch_path("a/", &patch.path, false);
    let b_path = format_patch_path("b/", &patch.path, false);
    let a_marker = format_patch_path("a/", &patch.path, true);
    let b_marker = format_patch_path("b/", &patch.path, true);

    match &hunk.kind {
        PatchHunkKind::ModeChange { old_mode, new_mode } => {
            if selected_lines.is_some_and(|s| !s.is_empty()) {
                return Err(HunkActionError::vcs(
                    "Line selection does not apply to a file mode change.",
                ));
            }
            let text =
                format!("diff --git {a_path} {b_path}\nold mode {old_mode}\nnew mode {new_mode}\n");
            Ok(BuiltPatch {
                bytes: text.into_bytes(),
                added: 0,
                removed: 0,
                removes_whole_untracked_file: false,
            })
        }
        PatchHunkKind::Rename { old_path, new_path } => {
            if selected_lines.is_some_and(|s| !s.is_empty()) {
                return Err(HunkActionError::vcs("Line selection does not apply to a rename."));
            }
            let a_old = format_patch_path("a/", old_path, false);
            let b_new = format_patch_path("b/", new_path, false);
            let text = format!(
                "diff --git {a_old} {b_new}\nsimilarity index 100%\nrename from {}\nrename to {}\n",
                format_rename_path(old_path),
                format_rename_path(new_path),
            );
            Ok(BuiltPatch {
                bytes: text.into_bytes(),
                added: 0,
                removed: 0,
                removes_whole_untracked_file: false,
            })
        }
        PatchHunkKind::EmptyFile { deleted, mode } => {
            if selected_lines.is_some_and(|s| !s.is_empty()) {
                return Err(HunkActionError::vcs(
                    "Line selection does not apply to an empty file.",
                ));
            }
            let mode_line = if *deleted {
                format!("deleted file mode {mode}")
            } else {
                format!("new file mode {mode}")
            };
            let text = format!("diff --git {a_path} {b_path}\n{mode_line}\n");
            Ok(BuiltPatch {
                bytes: text.into_bytes(),
                added: 0,
                removed: 0,
                removes_whole_untracked_file: patch.is_untracked
                    && !*deleted
                    && action == HunkAction::Discard,
            })
        }
        PatchHunkKind::Content { old_start, new_start, lines, .. } => {
            let total_changed = lines.iter().filter(|l| l.kind != PatchLineKind::Context).count();
            if total_changed == 0 {
                return Err(HunkActionError::vcs("This hunk has no changed lines."));
            }
            let mut selected_set: BTreeSet<usize> = BTreeSet::new();
            match selected_lines {
                None => {
                    for (idx, line) in lines.iter().enumerate() {
                        if line.kind != PatchLineKind::Context {
                            selected_set.insert(idx);
                        }
                    }
                }
                Some(chosen) => {
                    for &idx in chosen {
                        if lines.get(idx).is_some_and(|l| l.kind != PatchLineKind::Context) {
                            selected_set.insert(idx);
                        }
                    }
                }
            }
            if selected_set.is_empty() {
                return Err(HunkActionError::vcs(
                    "Select at least one added or removed line inside the hunk.",
                ));
            }

            let all_selected = selected_set.len() == total_changed;
            let single_content_hunk = patch.content_hunk_count() == 1;
            let is_reverse = matches!(action, HunkAction::Unstage | HunkAction::Discard);

            let mut selected_added = 0usize;
            let mut selected_removed = 0usize;
            for &idx in &selected_set {
                match lines[idx].kind {
                    PatchLineKind::Added => selected_added += 1,
                    PatchLineKind::Removed => selected_removed += 1,
                    PatchLineKind::Context => {}
                }
            }

            // Replay the EXACT full-file row & split alignment pass
            // (`to_diff_rows` -> `diff::side_by_side_indexed` -> `split_row_meta`)
            // used by the diff viewer, sharing the same 200,000-unit alignment
            // budget across all hunks and blocks so displayed pairs and patch
            // projection can never diverge (even when earlier blocks exhaust
            // the alignment budget).
            let (all_rows, all_row_meta) = to_diff_rows(patch);
            let pair_indices = diff::side_by_side_indexed(&all_rows);
            let all_split_meta = split_row_meta(&all_row_meta, &pair_indices);

            let mut emitted: Vec<EmittedLine<'_>> = Vec::with_capacity(lines.len() + 2);
            let clean_untracked_eol = !is_reverse && patch.is_untracked && patch.clean_eol_lf;

            for meta in all_split_meta {
                let SplitRowMeta::Pair { hunk_index: h, left_line, right_line, .. } = meta else {
                    continue;
                };
                if h != hunk_index {
                    continue;
                }
                if let (Some((l_idx, _)), Some((r_idx, _))) = (left_line, right_line)
                    && l_idx == r_idx
                {
                    let line = &lines[l_idx];
                    emitted.push(EmittedLine {
                        prefix: ' ',
                        raw_text: &line.raw_text,
                        has_newline: line.has_newline,
                    });
                    continue;
                }
                if !is_reverse {
                    if let Some((idx, _)) = left_line {
                        let line = &lines[idx];
                        emitted.push(EmittedLine {
                            prefix: if selected_set.contains(&idx) { '-' } else { ' ' },
                            raw_text: &line.raw_text,
                            has_newline: line.has_newline,
                        });
                    }
                    if let Some((idx, _)) = right_line
                        && selected_set.contains(&idx)
                    {
                        let line = &lines[idx];
                        let raw_text = if clean_untracked_eol && line.has_newline {
                            line.raw_text.strip_suffix('\r').unwrap_or(&line.raw_text)
                        } else {
                            &line.raw_text
                        };
                        emitted.push(EmittedLine {
                            prefix: '+',
                            raw_text,
                            has_newline: line.has_newline,
                        });
                    }
                } else {
                    if let Some((idx, _)) = left_line
                        && selected_set.contains(&idx)
                    {
                        let line = &lines[idx];
                        emitted.push(EmittedLine {
                            prefix: '-',
                            raw_text: &line.raw_text,
                            has_newline: line.has_newline,
                        });
                    }
                    if let Some((idx, _)) = right_line {
                        let line = &lines[idx];
                        emitted.push(EmittedLine {
                            prefix: if selected_set.contains(&idx) { '+' } else { ' ' },
                            raw_text: &line.raw_text,
                            has_newline: line.has_newline,
                        });
                    }
                }
            }
            // Within each contiguous non-context segment between `' '` lines,
            // stably place `-` lines ahead of `+` lines for canonical unified
            // diff output.
            let mut seg = 0usize;
            while seg < emitted.len() {
                if emitted[seg].prefix == ' ' {
                    seg += 1;
                    continue;
                }
                let mut seg_end = seg;
                while seg_end < emitted.len() && emitted[seg_end].prefix != ' ' {
                    seg_end += 1;
                }
                emitted[seg..seg_end]
                    .sort_by_key(|line| if line.prefix == '-' { 0u8 } else { 1u8 });
                seg = seg_end;
            }
            emitted = fixup_eof_lines(emitted, is_reverse);

            let out_old_count = emitted.iter().filter(|l| matches!(l.prefix, ' ' | '-')).count();
            let out_new_count = emitted.iter().filter(|l| matches!(l.prefix, ' ' | '+')).count();

            // Decide header shape based on file lifecycle and whether the file
            // is being created/deleted wholesale or modified partially.
            let mode = patch.file_mode.as_deref().unwrap_or("100644");
            let mut out = String::new();

            let (out_old_start, out_new_start) = if patch.is_new_file {
                if !is_reverse {
                    if patch.is_untracked {
                        // Untracked file (absent from index): build a single
                        // atomic `new file mode` patch against `/dev/null` so
                        // `git apply --cached` creates the index entry with the
                        // exact mode and selected lines in one step, failing
                        // closed without touching anything if another client
                        // staged the path concurrently.
                        out.push_str(&format!(
                            "diff --git {a_path} {b_path}\nnew file mode {mode}\n--- /dev/null\n+++ {b_marker}\n"
                        ));
                        (0, if out_new_count == 0 { 0 } else { 1 })
                    } else {
                        // File already exists in index as intent-to-add (`git add -N`).
                        out.push_str(&format!(
                            "diff --git {a_path} {b_path}\n--- {a_marker}\n+++ {b_marker}\n"
                        ));
                        let os = if out_old_count == 0 { 0 } else { *old_start };
                        let ns = if out_new_count == 0 {
                            0
                        } else if out_old_count == 0 {
                            os.saturating_add(1).max(1)
                        } else {
                            os
                        };
                        (os, ns)
                    }
                } else if all_selected && single_content_hunk {
                    // Unstaging or discarding all lines of a new file deletes
                    // it from the index / working tree cleanly.
                    out.push_str(&format!(
                        "diff --git {a_path} {b_path}\nnew file mode {mode}\n--- /dev/null\n+++ {b_marker}\n"
                    ));
                    (0, 1)
                } else {
                    // Partial unstage/discard of a new file: keep the file and
                    // remove only the selected lines.
                    out.push_str(&format!(
                        "diff --git {a_path} {b_path}\n--- {a_marker}\n+++ {b_marker}\n"
                    ));
                    let ns = if out_new_count == 0 { 0 } else { *new_start };
                    let os = if out_old_count == 0 {
                        0
                    } else if out_new_count == 0 {
                        ns.saturating_add(1).max(1)
                    } else {
                        ns
                    };
                    (os, ns)
                }
            } else if patch.is_deleted_file {
                if !is_reverse {
                    if all_selected && single_content_hunk {
                        out.push_str(&format!(
                            "diff --git {a_path} {b_path}\ndeleted file mode {mode}\n--- {a_marker}\n+++ /dev/null\n"
                        ));
                        (1, 0)
                    } else {
                        // Partial stage of a deleted file: delete only the
                        // selected lines from the index, keeping the rest.
                        out.push_str(&format!(
                            "diff --git {a_path} {b_path}\n--- {a_marker}\n+++ {b_marker}\n"
                        ));
                        let os = if out_old_count == 0 { 0 } else { *old_start };
                        let ns = if out_new_count == 0 { 0 } else { os };
                        (os, ns)
                    }
                } else {
                    // Unstaging or discarding a deleted file (whole or partial):
                    // the file does not exist on the target side yet, so reversing
                    // a `deleted file mode` patch recreates it with the selected lines.
                    out.push_str(&format!(
                        "diff --git {a_path} {b_path}\ndeleted file mode {mode}\n--- {a_marker}\n+++ /dev/null\n"
                    ));
                    (if out_old_count == 0 { 0 } else { 1 }, 0)
                }
            } else {
                // Normal modified file, or a content hunk inside a staged rename
                // (where the index already stores the file at `patch.path`).
                out.push_str(&format!(
                    "diff --git {a_path} {b_path}\n--- {a_marker}\n+++ {b_marker}\n"
                ));
                if !is_reverse {
                    let os = if out_old_count == 0 { 0 } else { *old_start };
                    let ns = if out_new_count == 0 {
                        0
                    } else if out_old_count == 0 {
                        os.saturating_add(1).max(1)
                    } else {
                        os
                    };
                    (os, ns)
                } else {
                    let ns = if out_new_count == 0 { 0 } else { *new_start };
                    let os = if out_old_count == 0 {
                        0
                    } else if out_new_count == 0 {
                        ns.saturating_add(1).max(1)
                    } else {
                        ns
                    };
                    (os, ns)
                }
            };

            out.push_str(&format!(
                "@@ -{out_old_start},{out_old_count} +{out_new_start},{out_new_count} @@\n"
            ));
            for line in emitted {
                out.push(line.prefix);
                out.push_str(line.raw_text);
                out.push('\n');
                if !line.has_newline {
                    out.push_str("\\ No newline at end of file\n");
                }
            }

            Ok(BuiltPatch {
                bytes: out.into_bytes(),
                added: selected_added,
                removed: selected_removed,
                removes_whole_untracked_file: patch.is_untracked
                    && action == HunkAction::Discard
                    && all_selected
                    && single_content_hunk,
            })
        }
    }
}

/// Repair EOF `\ No newline at end of file` markers across projected old and
/// new sides:
/// - Any context line lacking a newline that is followed by a line on the
///   projected opposite side is split into `-text` / `+text` so the trailing
///   newline is added on the side that continues.
/// - Any `+` or `-` line lacking a newline that is followed by another line on
///   its own projected side gets `has_newline = true` so `\ No newline` is
///   never emitted mid-file.
fn fixup_eof_lines<'a>(emitted: Vec<EmittedLine<'a>>, is_reverse: bool) -> Vec<EmittedLine<'a>> {
    let mut fixed = Vec::with_capacity(emitted.len() + 1);
    for (idx, line) in emitted.iter().enumerate() {
        if !line.has_newline {
            let tail = &emitted[idx + 1..];
            let followed_old = tail.iter().any(|next| matches!(next.prefix, ' ' | '-'));
            let followed_new = tail.iter().any(|next| matches!(next.prefix, ' ' | '+'));
            match line.prefix {
                ' ' => {
                    let followed_other = if !is_reverse { followed_new } else { followed_old };
                    if followed_other {
                        if !is_reverse {
                            fixed.push(EmittedLine {
                                prefix: '-',
                                raw_text: line.raw_text,
                                has_newline: false,
                            });
                            fixed.push(EmittedLine {
                                prefix: '+',
                                raw_text: line.raw_text,
                                has_newline: true,
                            });
                        } else {
                            fixed.push(EmittedLine {
                                prefix: '-',
                                raw_text: line.raw_text,
                                has_newline: true,
                            });
                            fixed.push(EmittedLine {
                                prefix: '+',
                                raw_text: line.raw_text,
                                has_newline: false,
                            });
                        }
                        continue;
                    }
                }
                '+' if followed_new => {
                    fixed.push(EmittedLine {
                        prefix: '+',
                        raw_text: line.raw_text,
                        has_newline: true,
                    });
                    continue;
                }
                '-' if followed_old => {
                    fixed.push(EmittedLine {
                        prefix: '-',
                        raw_text: line.raw_text,
                        has_newline: true,
                    });
                    continue;
                }
                _ => {}
            }
        }
        fixed.push(line.clone());
    }
    fixed
}

/// Sanitize a file basename into a short, filesystem-safe slug for backup names.
fn sanitize_backup_slug(file_path: &str) -> String {
    let base = file_path.rsplit('/').next().unwrap_or("file");
    let mut slug: String =
        base.chars().map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' }).take(32).collect();
    while slug.contains("--") {
        slug = slug.replace("--", "-");
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() { "file".to_owned() } else { slug.to_owned() }
}

fn sanitize_comment_line(text: &str) -> String {
    text.chars().map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch }).collect()
}

/// POSIX single-quote escaping safe for arbitrary paths in shell instructions.
fn posix_shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Whether `name` matches Tempest's exact backup filename format:
/// `<digits>-<slug>-<8-hex>.patch`. Pruning only ever unlinks files matching
/// this pattern.
fn is_tempest_backup_filename(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".patch") else {
        return false;
    };
    let Some((prefix, hex_id)) = stem.rsplit_once('-') else {
        return false;
    };
    if hex_id.len() != 8 || !hex_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let Some((ts, slug)) = prefix.split_once('-') else {
        return false;
    };
    !ts.is_empty()
        && ts.bytes().all(|b| b.is_ascii_digit())
        && !slug.is_empty()
        && slug.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Open (creating if missing) a private, non-symlink backup directory owned by
/// the current user with mode `0700`. Fails closed if `backup_dir` is a symlink,
/// non-directory, owned by another user, or cannot be `chmod 0700`.
#[cfg(unix)]
fn open_private_backup_dir(backup_dir: &Path) -> Result<std::os::fd::OwnedFd, VcsError> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;

    if let Some(parent) = backup_dir.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|error| {
            VcsError::new(format!(
                "Could not prepare parent directory for discard backups {}: {error}",
                parent.display()
            ))
        })?;
    }

    let dir_c = CString::new(backup_dir.as_os_str().as_bytes())
        .map_err(|_| VcsError::new("Discard backup directory path contains a NUL byte."))?;
    // `mkdir` never follows a final symlink and returns EEXIST if present.
    // SAFETY: `dir_c` is a valid NUL-terminated path.
    if unsafe { libc::mkdir(dir_c.as_ptr(), 0o700) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EEXIST) {
            return Err(VcsError::new(format!(
                "Could not create discard backup directory {}: {error}",
                backup_dir.display(),
                error = err
            )));
        }
    }

    // Open without following a symlink on the final component.
    // SAFETY: `dir_c` is a valid NUL-terminated path.
    let raw_fd = unsafe {
        libc::open(
            dir_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        let err = std::io::Error::last_os_error();
        return Err(match err.raw_os_error() {
            Some(libc::ELOOP | libc::ENOTDIR) => VcsError::new(format!(
                "Refusing to use discard backup directory {}: path is a symbolic link or not a directory.",
                backup_dir.display()
            )),
            _ => VcsError::new(format!(
                "Could not open discard backup directory {}: {err}",
                backup_dir.display()
            )),
        });
    }
    // SAFETY: `raw_fd` is a newly opened valid directory descriptor.
    let dir_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    let mut stat_buf: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir_fd` is valid and `stat_buf` is valid writable memory.
    if unsafe { libc::fstat(dir_fd.as_raw_fd(), &mut stat_buf) } != 0 {
        let err = std::io::Error::last_os_error();
        return Err(VcsError::new(format!(
            "Could not inspect discard backup directory {}: {err}",
            backup_dir.display()
        )));
    }
    if (stat_buf.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(VcsError::new(format!(
            "Discard backup path {} is not a directory.",
            backup_dir.display()
        )));
    }
    // SAFETY: `geteuid` has no preconditions.
    if stat_buf.st_uid != unsafe { libc::geteuid() } {
        return Err(VcsError::new(format!(
            "Refusing to use discard backup directory {}: owned by another user.",
            backup_dir.display()
        )));
    }
    // SAFETY: `dir_fd` is a valid open directory fd owned by the current user.
    if unsafe { libc::fchmod(dir_fd.as_raw_fd(), 0o700) } != 0 {
        let err = std::io::Error::last_os_error();
        return Err(VcsError::new(format!(
            "Could not set private permissions on discard backup directory {}: {err}",
            backup_dir.display()
        )));
    }
    Ok(dir_fd)
}

/// Split an optional trailing `:port` from an SSH destination (`user@host:2222`
/// or `[::1]:2222`), returning `None` if `target` is unsafe for `ssh` CLI args.
fn parse_ssh_destination(target: &str) -> Option<(&str, Option<&str>)> {
    if target.is_empty()
        || target.starts_with('-')
        || target.contains("://")
        || target.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return None;
    }
    if let Some((host_part, port_part)) = target.rsplit_once(':')
        && !port_part.is_empty()
        && port_part.bytes().all(|b| b.is_ascii_digit())
    {
        if let Some(bracketed) = host_part.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            return (!bracketed.is_empty()).then_some((bracketed, Some(port_part)));
        }
        if !host_part.is_empty() && !host_part.contains(':') {
            return Some((host_part, Some(port_part)));
        }
    }
    Some((target, None))
}

/// Format a safe, shell-escaped restore instruction for a saved discard backup.
pub fn format_restore_command(
    restore_target: Option<&RestoreTarget>,
    worktree_label: &str,
    backup_path: &Path,
) -> String {
    let quoted_backup = posix_shell_quote(&backup_path.to_string_lossy());
    match restore_target {
        Some(RestoreTarget::Local(root)) if !root.is_empty() => {
            format!("git -C {} apply {}", posix_shell_quote(root), quoted_backup)
        }
        Some(RestoreTarget::Ssh { target, remote_root, .. }) => {
            if let Some((dest, port)) = parse_ssh_destination(target) {
                let remote_cmd = format!("git -C {} apply", posix_shell_quote(remote_root));
                if let Some(port) = port {
                    format!(
                        "ssh -p {} -- {} {} < {}",
                        posix_shell_quote(port),
                        posix_shell_quote(dest),
                        posix_shell_quote(&remote_cmd),
                        quoted_backup
                    )
                } else {
                    format!(
                        "ssh -- {} {} < {}",
                        posix_shell_quote(dest),
                        posix_shell_quote(&remote_cmd),
                        quoted_backup
                    )
                }
            } else {
                format!(
                    "stream {} into `git -C {} apply` on host {} (through herdr-core)",
                    quoted_backup,
                    posix_shell_quote(remote_root),
                    posix_shell_quote(target)
                )
            }
        }
        Some(RestoreTarget::HerdrMachine { machine, remote_root, .. }) => {
            format!(
                "stream {} into `git -C {} apply` on herdr-core host {} (custom transport)",
                quoted_backup,
                posix_shell_quote(remote_root),
                posix_shell_quote(machine)
            )
        }
        _ if crate::hosts::parse_host_path(worktree_label).is_some() => {
            format!(
                "stream {} into `git apply` inside {} via your verified SSH connection",
                quoted_backup,
                posix_shell_quote(worktree_label)
            )
        }
        _ => format!("git apply {quoted_backup}"),
    }
}

/// Read a saved discard backup file relative to a verified, owner-private,
/// non-symlink `backup_dir`, refusing symlinks on both the directory and the
/// filename, up to [`MAX_PATCH_BYTES`] + 64 KiB.
pub fn read_discard_backup_bytes_in_dir(
    backup_dir: &Path,
    filename: &str,
) -> Result<Vec<u8>, VcsError> {
    use std::io::Read as _;
    if filename.is_empty()
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains('\0')
        || filename == "."
        || filename == ".."
    {
        return Err(VcsError::new("Invalid discard backup filename."));
    }
    let max_bytes = MAX_PATCH_BYTES + 64 * 1024;
    let display_path = backup_dir.join(filename);
    #[cfg(unix)]
    let file = {
        use std::ffi::CString;
        use std::os::fd::{AsRawFd as _, FromRawFd as _};

        let Some(dir_fd) = open_private_backup_dir_existing(backup_dir)? else {
            return Err(VcsError::new(format!(
                "Discard backup directory {} does not exist.",
                backup_dir.display()
            )));
        };
        let file_c = CString::new(filename)
            .map_err(|_| VcsError::new("Backup filename contains a NUL byte."))?;
        // SAFETY: `dir_fd` is a verified non-symlink directory fd owned by the
        // current user and `file_c` is a single NUL-terminated leaf name.
        let raw_fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                file_c.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw_fd < 0 {
            let err = std::io::Error::last_os_error();
            return Err(VcsError::new(format!(
                "Could not open discard backup {}: {err}",
                display_path.display()
            )));
        }
        // SAFETY: `raw_fd` is a newly opened valid file descriptor.
        unsafe { std::fs::File::from_raw_fd(raw_fd) }
    };
    #[cfg(not(unix))]
    let file = std::fs::File::open(&display_path).map_err(|err| {
        VcsError::new(format!("Could not open discard backup {}: {err}", display_path.display()))
    })?;

    let meta = file.metadata().map_err(|err| {
        VcsError::new(format!("Could not inspect discard backup {}: {err}", display_path.display()))
    })?;
    if !meta.is_file() {
        return Err(VcsError::new(format!(
            "Discard backup {} is not a regular file.",
            display_path.display()
        )));
    }
    let mut buf = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut buf).map_err(|err| {
        VcsError::new(format!("Could not read discard backup {}: {err}", display_path.display()))
    })?;
    if buf.len() as u64 > max_bytes {
        return Err(VcsError::new("Discard backup exceeds maximum supported patch size."));
    }
    Ok(buf)
}

/// Read a saved discard backup file without following symlinks on either its
/// parent directory or the file itself, up to [`MAX_PATCH_BYTES`] + 64 KiB.
pub fn read_discard_backup_bytes(backup_path: &Path) -> Result<Vec<u8>, VcsError> {
    let Some(parent) = backup_path.parent() else {
        return Err(VcsError::new("Discard backup path has no parent directory."));
    };
    let Some(filename) = backup_path.file_name().and_then(|n| n.to_str()) else {
        return Err(VcsError::new("Discard backup path has an invalid filename."));
    };
    read_discard_backup_bytes_in_dir(parent, filename)
}

/// Errors returned when restoring a saved discard backup patch.
#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub enum RestoreDiscardError {
    /// The patch no longer applies cleanly to the current working tree (zero
    /// changes were written).
    #[error(
        "Could not restore discarded changes to “{file_path}”: the backup patch no longer applies cleanly ({detail}). No changes were made."
    )]
    DoesNotApply { file_path: String, detail: String },
    /// The backup belongs to a different worktree than the one being restored into.
    #[error("This backup belongs to {actual}, not {expected}.")]
    WorktreeMismatch { expected: String, actual: String },
    /// The backup file was edited or replaced on disk after it was previewed.
    #[error(
        "This backup changed on disk since it was previewed. Refresh the list to inspect the updated patch before restoring."
    )]
    BackupChanged,
    /// The SSH host alias now resolves to a different herdr-core machine than
    /// the one that originally produced this backup (zero patch bytes were sent).
    #[error(
        "SSH host target changed since this backup was saved; restore refused without sending patch data."
    )]
    MachineMismatch,
    /// A legacy remote backup has no recorded machine identity, so Tempest
    /// refuses to send it automatically over a mutable SSH alias.
    #[error(
        "This older remote backup does not record which SSH host it came from, so Tempest will not send it automatically. Open the patch file to inspect or apply it manually."
    )]
    UnverifiedRemoteBackup,
    /// The backup file is malformed, empty, or unsafe to apply.
    #[error("{0}")]
    InvalidBackup(String),
    /// Any other Git or I/O failure.
    #[error("{0}")]
    Vcs(#[from] VcsError),
}

/// Outcome of restoring a saved discard backup patch to the working tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoreDiscardResult {
    pub file_path: String,
    pub added: usize,
    pub removed: usize,
    pub backup_path: PathBuf,
    pub restored_at_ms: u64,
    pub mode_restored: Option<u32>,
    /// Non-fatal post-apply warning (e.g. if marking the backup restored or
    /// restoring private permissions failed after the patch itself applied).
    pub warning: Option<String>,
}

/// Metadata + bounded patch preview for one saved discard backup shown in the
/// Restore Discarded Changes list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscardBackupSummary {
    /// Filename inside `discard-backups/`.
    pub id: String,
    pub path: PathBuf,
    pub worktree: String,
    pub file_path: String,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored_at_ms: Option<u64>,
    pub added: usize,
    pub removed: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_mode: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    /// SHA-256 hex digest of the patch body bytes (`diff --git ...`), binding
    /// a previewed backup to its exact contents.
    pub patch_sha256: String,
    pub is_new_file: bool,
    pub preview: String,
    pub preview_truncated: bool,
}

/// Options for saving a discard backup with full recovery metadata.
#[derive(Clone, Copy, Debug, Default)]
pub struct DiscardBackupOptions<'a> {
    pub restore_target: Option<&'a RestoreTarget>,
    pub added: usize,
    pub removed: usize,
    /// Original POSIX mode (`st_mode & 0o777`) when wholly discarding an
    /// untracked file, so restoring it can preserve non-Git modes like `0600`.
    pub original_mode: Option<u32>,
    /// Original POSIX group ID (`st_gid`) when group permissions affect access
    /// (e.g. `0640`), so external staging restores the exact group or fails closed.
    pub original_gid: Option<u32>,
}

/// Parsed contents of a saved discard backup file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedDiscardBackup {
    pub worktree: String,
    pub file_path: String,
    pub created_at_ms: u64,
    pub restored_at_ms: Option<u64>,
    pub added: usize,
    pub removed: usize,
    pub original_mode: Option<u32>,
    pub original_gid: Option<u32>,
    pub machine_id: Option<String>,
    /// Exact patch body bytes starting at `diff --git `.
    pub patch_body: Vec<u8>,
    /// SHA-256 hex digest of `patch_body`.
    pub patch_sha256: String,
    pub is_new_file_patch: bool,
    pub preview: String,
    pub preview_truncated: bool,
}

/// Maximum number of lines included in a backup preview inside the UI list.
const MAX_BACKUP_PREVIEW_LINES: usize = 200;

/// Maximum UTF-8 bytes included in a backup preview inside the UI list.
const MAX_BACKUP_PREVIEW_BYTES: usize = 16 * 1024;

/// Format a relative timestamp like "just now", "4m ago", "2h ago", "3d ago".
pub fn format_backup_age(created_at_ms: u64, now_ms: u64) -> String {
    let diff_secs = now_ms.saturating_sub(created_at_ms) / 1000;
    if diff_secs < 45 {
        "just now".to_owned()
    } else if diff_secs < 90 {
        "1m ago".to_owned()
    } else if diff_secs < 60 * 60 {
        format!("{}m ago", diff_secs / 60)
    } else if diff_secs < 24 * 60 * 60 {
        format!("{}h ago", diff_secs / 3600)
    } else {
        format!("{}d ago", diff_secs / 86_400)
    }
}

/// Save a recoverable discard backup patch under `backup_dir` (e.g.
/// `Paths::discard_backups_dir()`) with `0700`/`0600` permissions before
/// running `git apply --reverse`, without following symlinks.
///
/// Syncs both the backup file and its containing directory entry before
/// returning so a crash cannot lose the backup after discard. Does **not**
/// prune older backups; call [`prune_discard_backups`] only after the discard
/// itself has succeeded.
pub fn save_discard_backup(
    backup_dir: &Path,
    worktree_label: &str,
    file_path: &str,
    patch_bytes: &[u8],
) -> Result<PathBuf, VcsError> {
    save_discard_backup_with_options(
        backup_dir,
        worktree_label,
        file_path,
        patch_bytes,
        DiscardBackupOptions::default(),
    )
}

/// Variant of [`save_discard_backup`] accepting a verified [`RestoreTarget`]
/// so remote SSH worktrees record the verified SSH destination (or custom
/// transport note) rather than guessing `ssh <alias>`.
pub fn save_discard_backup_with_target(
    backup_dir: &Path,
    worktree_label: &str,
    restore_target: Option<&RestoreTarget>,
    file_path: &str,
    patch_bytes: &[u8],
) -> Result<PathBuf, VcsError> {
    save_discard_backup_with_options(
        backup_dir,
        worktree_label,
        file_path,
        patch_bytes,
        DiscardBackupOptions { restore_target, ..DiscardBackupOptions::default() },
    )
}

/// Variant of [`save_discard_backup`] recording line counts, creation timestamp,
/// verified [`RestoreTarget`], and optional untracked POSIX mode in the header.
pub fn save_discard_backup_with_options(
    backup_dir: &Path,
    worktree_label: &str,
    file_path: &str,
    patch_bytes: &[u8],
    options: DiscardBackupOptions<'_>,
) -> Result<PathBuf, VcsError> {
    let now_ms =
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    let slug = sanitize_backup_slug(file_path);
    let short_id = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let filename = format!("{now_ms}-{slug}-{short_id}.patch");
    let backup_path = backup_dir.join(&filename);

    let restore_cmd = format_restore_command(options.restore_target, worktree_label, &backup_path);
    let mut header = format!(
        "# Saved by Tempest before discarding changes\n\
         # Worktree: {}\n\
         # File: {}\n\
         # Created-At-Ms: {now_ms}\n\
         # Lines: +{} -{}\n",
        sanitize_comment_line(worktree_label),
        sanitize_comment_line(file_path),
        options.added,
        options.removed,
    );
    if let Some(mode) = options.original_mode {
        header.push_str(&format!("# Original-Mode: {:04o}\n", mode & 0o777));
    }
    if let Some(gid) = options.original_gid {
        header.push_str(&format!("# Original-Gid: {gid}\n"));
    }
    if let Some(machine_id) = options.restore_target.and_then(RestoreTarget::machine_id) {
        header.push_str(&format!("# Machine-Id: {}\n", sanitize_comment_line(machine_id)));
    }
    header.push_str(&format!("# Restore with: {}\n\n", sanitize_comment_line(&restore_cmd)));

    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::fd::{AsRawFd as _, FromRawFd as _};

        let dir_fd = open_private_backup_dir(backup_dir)?;
        let file_c = CString::new(filename.as_str())
            .map_err(|_| VcsError::new("Backup filename contains a NUL byte."))?;
        // SAFETY: `dir_fd` is a valid verified directory fd and `file_c` is NUL-terminated.
        let raw_file = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                file_c.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if raw_file < 0 {
            let err = std::io::Error::last_os_error();
            return Err(VcsError::new(format!(
                "Could not save discard backup {}: {err}",
                backup_path.display()
            )));
        }
        // SAFETY: `raw_file` is a newly opened valid file descriptor.
        let mut file = unsafe { std::fs::File::from_raw_fd(raw_file) };
        let write_res = (|| -> std::io::Result<()> {
            file.write_all(header.as_bytes())?;
            file.write_all(patch_bytes)?;
            file.sync_all()?;
            // Sync the containing directory entry so the new backup filename
            // is durable before authorizing the destructive discard.
            // SAFETY: `dir_fd` is a valid open directory fd.
            if unsafe { libc::fsync(dir_fd.as_raw_fd()) } != 0 {
                let err = std::io::Error::last_os_error();
                // Ignore EINVAL / ENOTSUP on filesystems that don't support
                // fsync on directory descriptors (e.g. virtual/memory mounts).
                if !matches!(err.raw_os_error(), Some(libc::EINVAL | libc::ENOTSUP)) {
                    return Err(err);
                }
            }
            Ok(())
        })();
        if let Err(error) = write_res {
            // SAFETY: `dir_fd` and `file_c` are valid; unlink relative to `dir_fd`.
            unsafe {
                libc::unlinkat(dir_fd.as_raw_fd(), file_c.as_ptr(), 0);
            }
            return Err(VcsError::new(format!(
                "Could not write discard backup {}: {error}",
                backup_path.display()
            )));
        }
    }

    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(backup_dir).map_err(|error| {
            VcsError::new(format!(
                "Could not create discard backup directory {}: {error}",
                backup_dir.display()
            ))
        })?;
        let mut file =
            std::fs::OpenOptions::new().write(true).create_new(true).open(&backup_path).map_err(
                |error| {
                    VcsError::new(format!(
                        "Could not save discard backup {}: {error}",
                        backup_path.display()
                    ))
                },
            )?;
        let write_res = (|| -> std::io::Result<()> {
            file.write_all(header.as_bytes())?;
            file.write_all(patch_bytes)?;
            file.sync_all()
        })();
        if let Err(error) = write_res {
            let _ = std::fs::remove_file(&backup_path);
            return Err(VcsError::new(format!(
                "Could not write discard backup {}: {error}",
                backup_path.display()
            )));
        }
    }

    Ok(backup_path)
}

/// Parse creation timestamp from a Tempest backup filename `<now_ms>-...`,
/// returning `None` if it cannot be decoded.
fn parse_backup_filename_ms(name: &str) -> Option<u64> {
    let (prefix, _) = name.split_once('-')?;
    if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    prefix.parse::<u64>().ok()
}

fn backup_created_time(name: &str, fallback_mtime: SystemTime) -> SystemTime {
    parse_backup_filename_ms(name)
        .and_then(|ms| UNIX_EPOCH.checked_add(Duration::from_millis(ms)))
        .unwrap_or(fallback_mtime)
}

/// Validate that a relative patch target path does not escape the repository
/// or touch `.git` metadata.
fn validate_restore_target_path(path: &str) -> Result<(), VcsError> {
    validate_relative_path(path)?;
    for component in Path::new(path).components() {
        if let Component::Normal(name) = component
            && name == ".git"
        {
            return Err(VcsError::new(format!("Refusing patch touching .git metadata: {path}")));
        }
    }
    Ok(())
}

/// Compare two worktree labels (either `ssh://<machine>/<path>` or local paths).
pub fn worktrees_match(expected: &str, actual: &str) -> bool {
    if expected == actual {
        return true;
    }
    if let (Some((em, er)), Some((am, ar))) =
        (crate::hosts::parse_host_path(expected), crate::hosts::parse_host_path(actual))
    {
        return em == am && er.trim_end_matches('/') == ar.trim_end_matches('/');
    }
    if crate::hosts::parse_host_path(expected).is_some()
        || crate::hosts::parse_host_path(actual).is_some()
    {
        return false;
    }
    if expected.trim_end_matches('/') == actual.trim_end_matches('/') {
        return true;
    }
    match (std::fs::canonicalize(expected), std::fs::canonicalize(actual)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Parse a saved discard backup's header comments and patch body, validating
/// that it contains a single safe `diff --git` section.
pub fn parse_discard_backup_bytes(
    bytes: &[u8],
    filename_hint: Option<&str>,
    fallback_mtime_ms: Option<u64>,
) -> Result<ParsedDiscardBackup, RestoreDiscardError> {
    let text = std::str::from_utf8(bytes).map_err(|_| {
        RestoreDiscardError::InvalidBackup("Discard backup is not valid UTF-8.".into())
    })?;

    let mut worktree: Option<String> = None;
    let mut header_file: Option<String> = None;
    let mut created_at_ms: Option<u64> = None;
    let mut restored_at_ms: Option<u64> = None;
    let mut header_lines: Option<(usize, usize)> = None;
    let mut original_mode: Option<u32> = None;
    let mut original_gid: Option<u32> = None;
    let mut machine_id: Option<String> = None;

    let mut patch_offset = text.len();
    let mut offset = 0usize;
    for chunk in text.split_inclusive('\n') {
        let trimmed = chunk.trim_end_matches(['\r', '\n']);
        if trimmed.starts_with("diff --git ") {
            patch_offset = offset;
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("# ") {
            if let Some(val) = rest.strip_prefix("Worktree: ") {
                worktree = Some(val.to_owned());
            } else if let Some(val) = rest.strip_prefix("File: ") {
                header_file = Some(val.to_owned());
            } else if let Some(val) = rest.strip_prefix("Created-At-Ms: ") {
                created_at_ms = val.trim().parse::<u64>().ok();
            } else if let Some(val) = rest.strip_prefix("Restored-At-Ms: ") {
                restored_at_ms = val.trim().parse::<u64>().ok();
            } else if let Some(val) = rest.strip_prefix("Machine-Id: ") {
                let id = val.trim();
                if !id.is_empty() {
                    machine_id = Some(id.to_owned());
                }
            } else if let Some(val) = rest.strip_prefix("Lines: ") {
                let mut parts = val.split_whitespace();
                if let (Some(a), Some(r)) = (parts.next(), parts.next())
                    && let (Some(a), Some(r)) = (a.strip_prefix('+'), r.strip_prefix('-'))
                    && let (Ok(added), Ok(removed)) = (a.parse::<usize>(), r.parse::<usize>())
                {
                    header_lines = Some((added, removed));
                }
            } else if let Some(val) = rest.strip_prefix("Original-Mode: ") {
                let trimmed_mode = val.trim();
                if !trimmed_mode.is_empty()
                    && trimmed_mode.len() <= 4
                    && trimmed_mode.bytes().all(|b| (b'0'..=b'7').contains(&b))
                    && let Ok(parsed_mode) = u32::from_str_radix(trimmed_mode, 8)
                    && parsed_mode <= 0o777
                {
                    original_mode = Some(parsed_mode);
                }
            } else if let Some(val) = rest.strip_prefix("Original-Gid: ") {
                let trimmed_gid = val.trim();
                if !trimmed_gid.is_empty()
                    && trimmed_gid.bytes().all(|b| b.is_ascii_digit())
                    && let Ok(parsed_gid) = trimmed_gid.parse::<u32>()
                {
                    original_gid = Some(parsed_gid);
                }
            }
        }
        offset += chunk.len();
    }

    let patch_body = &text[patch_offset..];
    if patch_body.is_empty() || !patch_body.starts_with("diff --git ") {
        return Err(RestoreDiscardError::InvalidBackup(
            "Discard backup does not contain a valid git patch.".into(),
        ));
    }
    let sections = split_diff_sections(patch_body);
    if sections.len() != 1 {
        return Err(RestoreDiscardError::InvalidBackup(
            "Discard backup must contain exactly one file patch.".into(),
        ));
    }
    let section = sections[0];
    let (old_path, new_path, deleted) = section_paths(section);
    let patch_file_path = if deleted {
        old_path.clone().or(new_path.clone())
    } else {
        new_path.clone().or(old_path.clone())
    }
    .ok_or_else(|| {
        RestoreDiscardError::InvalidBackup("Discard backup patch has no valid file path.".into())
    })?;
    if let Some(old) = &old_path {
        validate_restore_target_path(old).map_err(|e| RestoreDiscardError::InvalidBackup(e.0))?;
    }
    if let Some(new) = &new_path {
        validate_restore_target_path(new).map_err(|e| RestoreDiscardError::InvalidBackup(e.0))?;
    }
    validate_restore_target_path(&patch_file_path)
        .map_err(|e| RestoreDiscardError::InvalidBackup(e.0))?;

    let is_new_file_patch = section
        .lines()
        .take_while(|l| !l.starts_with("@@ "))
        .any(|l| l.starts_with("new file mode "));

    // Compute exact line counts from hunks (works for both new and legacy backups).
    let (added, removed) = match header_lines {
        Some(counts) => counts,
        None => count_patch_lines(section),
    };

    let created_at_ms = created_at_ms
        .or_else(|| filename_hint.and_then(parse_backup_filename_ms))
        .or(fallback_mtime_ms)
        .unwrap_or(0);

    // Build bounded preview of the patch body (skipping Tempest's comment header).
    let mut preview = String::new();
    let mut preview_truncated = false;
    for (line_count, line) in patch_body.lines().enumerate() {
        if line_count >= MAX_BACKUP_PREVIEW_LINES
            || preview.len().saturating_add(line.len() + 1) > MAX_BACKUP_PREVIEW_BYTES
        {
            preview_truncated = true;
            break;
        }
        if !preview.is_empty() {
            preview.push('\n');
        }
        preview.push_str(line);
    }

    // Prefer the path verified inside the `diff --git` section so header comments
    // can never redirect mode restoration to an unrelated file.
    let _ = header_file;

    let patch_body_bytes = patch_body.as_bytes().to_vec();
    let worktree_str = worktree.unwrap_or_default();
    let patch_sha256 = compute_discard_backup_digest(
        &worktree_str,
        machine_id.as_deref(),
        original_mode,
        original_gid,
        &patch_body_bytes,
    );

    Ok(ParsedDiscardBackup {
        worktree: worktree_str,
        file_path: patch_file_path,
        created_at_ms,
        restored_at_ms,
        added,
        removed,
        original_mode,
        original_gid,
        machine_id,
        patch_body: patch_body_bytes,
        patch_sha256,
        is_new_file_patch,
        preview,
        preview_truncated,
    })
}

/// Reconstruct exact original file bytes from a single-file `new file mode`
/// unified patch so wholly discarded untracked files can be staged with their
/// private POSIX mode BEFORE being exclusively linked into the working tree.
pub fn extract_new_file_bytes_from_patch(
    patch_bytes: &[u8],
) -> Result<Vec<u8>, RestoreDiscardError> {
    let text = std::str::from_utf8(patch_bytes).map_err(|_| {
        RestoreDiscardError::InvalidBackup("Discard backup patch is not valid UTF-8.".into())
    })?;
    let mut in_hunk = false;
    let mut expected_new_count: Option<usize> = None;
    let mut actual_lines = 0usize;
    let mut out = Vec::new();
    let mut saw_new_file_mode = false;

    for raw_chunk in text.split_inclusive('\n') {
        let line = raw_chunk.strip_suffix('\n').unwrap_or(raw_chunk);
        if !in_hunk {
            if line.starts_with("new file mode ") {
                saw_new_file_mode = true;
            } else if line.starts_with("@@ ") {
                if !saw_new_file_mode {
                    return Err(RestoreDiscardError::InvalidBackup(
                        "Patch is not a new-file patch.".into(),
                    ));
                }
                // Parse `@@ -0,0 +1,N @@` (or `@@ -0,0 +1 @@`).
                let header_inner = line
                    .strip_prefix("@@ ")
                    .and_then(|rest| rest.split(" @@").next())
                    .ok_or_else(|| {
                        RestoreDiscardError::InvalidBackup(
                            "Malformed hunk header in backup.".into(),
                        )
                    })?;
                let mut parts = header_inner.split_whitespace();
                let old_part = parts.next().unwrap_or_default();
                let new_part = parts.next().unwrap_or_default();
                if old_part != "-0,0" && old_part != "-0" {
                    return Err(RestoreDiscardError::InvalidBackup(
                        "Expected empty old range in new-file backup patch.".into(),
                    ));
                }
                let new_spec = new_part.strip_prefix('+').ok_or_else(|| {
                    RestoreDiscardError::InvalidBackup("Malformed new range in backup.".into())
                })?;
                let count = match new_spec.split_once(',') {
                    Some((_, c)) => c.parse::<usize>().map_err(|_| {
                        RestoreDiscardError::InvalidBackup("Malformed line count in backup.".into())
                    })?,
                    None => 1,
                };
                expected_new_count = Some(count);
                in_hunk = true;
            }
            continue;
        }
        if let Some(added) = line.strip_prefix('+') {
            out.extend_from_slice(added.as_bytes());
            out.push(b'\n');
            actual_lines += 1;
        } else if line == "\\ No newline at end of file" {
            if out.last() == Some(&b'\n') {
                out.pop();
            }
        } else if line.is_empty() && expected_new_count == Some(actual_lines) {
            break;
        } else {
            return Err(RestoreDiscardError::InvalidBackup(
                "Unexpected line inside new-file backup patch.".into(),
            ));
        }
    }

    if !saw_new_file_mode {
        return Err(RestoreDiscardError::InvalidBackup("Patch is not a new-file patch.".into()));
    }
    if let Some(expected) = expected_new_count
        && actual_lines != expected
    {
        return Err(RestoreDiscardError::InvalidBackup(format!(
            "Backup line count mismatch: expected {expected}, found {actual_lines}."
        )));
    }
    Ok(out)
}

fn count_patch_lines(section: &str) -> (usize, usize) {
    let mut in_hunk = false;
    let mut added = 0usize;
    let mut removed = 0usize;
    for line in section.lines() {
        if line.starts_with("@@ ") {
            in_hunk = true;
            continue;
        }
        if !in_hunk {
            continue;
        }
        if line.starts_with('+') {
            added += 1;
        } else if line.starts_with('-') {
            removed += 1;
        }
    }
    (added, removed)
}

#[cfg(unix)]
fn open_private_backup_dir_existing(
    backup_dir: &Path,
) -> Result<Option<std::os::fd::OwnedFd>, VcsError> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;

    let dir_c = CString::new(backup_dir.as_os_str().as_bytes())
        .map_err(|_| VcsError::new("Backup directory path contains a NUL byte."))?;
    // SAFETY: `dir_c` is a valid NUL-terminated path; `O_DIRECTORY | O_NOFOLLOW`
    // refuses symlinks and non-directories without creating anything.
    let raw_fd = unsafe {
        libc::open(
            dir_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        let err = std::io::Error::last_os_error();
        return match err.raw_os_error() {
            Some(libc::ENOENT) => Ok(None),
            Some(libc::ELOOP | libc::ENOTDIR) => Err(VcsError::new(format!(
                "Refusing to read discard backup directory {}: path is a symbolic link or not a directory.",
                backup_dir.display()
            ))),
            _ => Err(VcsError::new(format!(
                "Could not open discard backup directory {}: {err}",
                backup_dir.display()
            ))),
        };
    }
    // SAFETY: `raw_fd` is a newly opened valid directory fd.
    let dir_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let mut stat_buf: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir_fd` is valid.
    if unsafe { libc::fstat(dir_fd.as_raw_fd(), &mut stat_buf) } != 0 {
        let err = std::io::Error::last_os_error();
        return Err(VcsError::new(format!(
            "Could not inspect discard backup directory {}: {err}",
            backup_dir.display()
        )));
    }
    if (stat_buf.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(VcsError::new(format!(
            "Discard backup path {} is not a directory.",
            backup_dir.display()
        )));
    }
    // SAFETY: `geteuid` has no preconditions.
    if stat_buf.st_uid != unsafe { libc::geteuid() } {
        return Err(VcsError::new(format!(
            "Refusing to read discard backup directory {}: owned by another user.",
            backup_dir.display()
        )));
    }
    Ok(Some(dir_fd))
}

/// List saved Tempest discard backups in `backup_dir`, optionally filtered to
/// `worktree_filter`, sorted newest first. Never follows symlinks and never
/// creates `backup_dir` if it does not exist yet.
pub fn list_discard_backups(
    backup_dir: &Path,
    worktree_filter: Option<&str>,
) -> Result<Vec<DiscardBackupSummary>, VcsError> {
    use std::io::Read as _;
    let max_bytes = MAX_PATCH_BYTES + 64 * 1024;
    let mut summaries = Vec::new();

    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::fd::{AsRawFd as _, FromRawFd as _};

        let Some(dir_fd) = open_private_backup_dir_existing(backup_dir)? else {
            return Ok(Vec::new());
        };
        let entries = std::fs::read_dir(backup_dir).map_err(|err| {
            VcsError::new(format!(
                "Could not list discard backups in {}: {err}",
                backup_dir.display()
            ))
        })?;
        for entry in entries.flatten() {
            let name_os = entry.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            if !is_tempest_backup_filename(name) {
                continue;
            }
            let Ok(name_c) = CString::new(name) else {
                continue;
            };
            // SAFETY: `dir_fd` and `name_c` are valid; `O_NOFOLLOW | O_NONBLOCK`
            // refuses symlinks and FIFOs.
            let raw_fd = unsafe {
                libc::openat(
                    dir_fd.as_raw_fd(),
                    name_c.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                )
            };
            if raw_fd < 0 {
                continue;
            }
            // SAFETY: `raw_fd` is a newly opened valid file descriptor.
            let file = unsafe { std::fs::File::from_raw_fd(raw_fd) };
            let Ok(meta) = file.metadata() else {
                continue;
            };
            if !meta.is_file() || meta.len() > max_bytes {
                continue;
            }
            let fallback_mtime_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64);
            let mut buf = Vec::new();
            if file.take(max_bytes + 1).read_to_end(&mut buf).is_err()
                || buf.len() as u64 > max_bytes
            {
                continue;
            }
            let Ok(parsed) = parse_discard_backup_bytes(&buf, Some(name), fallback_mtime_ms) else {
                continue;
            };
            if let Some(expected_wt) = worktree_filter
                && (parsed.worktree.is_empty() || !worktrees_match(expected_wt, &parsed.worktree))
            {
                continue;
            }
            summaries.push(DiscardBackupSummary {
                id: name.to_owned(),
                path: backup_dir.join(name),
                worktree: parsed.worktree,
                file_path: parsed.file_path,
                created_at_ms: parsed.created_at_ms,
                restored_at_ms: parsed.restored_at_ms,
                added: parsed.added,
                removed: parsed.removed,
                original_mode: parsed.original_mode,
                machine_id: parsed.machine_id,
                patch_sha256: parsed.patch_sha256,
                is_new_file: parsed.is_new_file_patch,
                preview: parsed.preview,
                preview_truncated: parsed.preview_truncated,
            });
        }
    }

    #[cfg(not(unix))]
    {
        if !backup_dir.exists() {
            return Ok(Vec::new());
        }
        let entries = std::fs::read_dir(backup_dir).map_err(|err| {
            VcsError::new(format!(
                "Could not list discard backups in {}: {err}",
                backup_dir.display()
            ))
        })?;
        for entry in entries.flatten() {
            let name_os = entry.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            if !is_tempest_backup_filename(name) {
                continue;
            }
            let path = entry.path();
            let Ok(file) = std::fs::File::open(&path) else {
                continue;
            };
            let Ok(meta) = file.metadata() else {
                continue;
            };
            if !meta.is_file() || meta.len() > max_bytes {
                continue;
            }
            let fallback_mtime_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64);
            let mut buf = Vec::new();
            if file.take(max_bytes + 1).read_to_end(&mut buf).is_err()
                || buf.len() as u64 > max_bytes
            {
                continue;
            }
            let Ok(parsed) = parse_discard_backup_bytes(&buf, Some(name), fallback_mtime_ms) else {
                continue;
            };
            if let Some(expected_wt) = worktree_filter
                && (parsed.worktree.is_empty() || !worktrees_match(expected_wt, &parsed.worktree))
            {
                continue;
            }
            summaries.push(DiscardBackupSummary {
                id: name.to_owned(),
                path,
                worktree: parsed.worktree,
                file_path: parsed.file_path,
                created_at_ms: parsed.created_at_ms,
                restored_at_ms: parsed.restored_at_ms,
                added: parsed.added,
                removed: parsed.removed,
                original_mode: parsed.original_mode,
                machine_id: parsed.machine_id,
                patch_sha256: parsed.patch_sha256,
                is_new_file: parsed.is_new_file_patch,
                preview: parsed.preview,
                preview_truncated: parsed.preview_truncated,
            });
        }
    }

    summaries.sort_by(|a, b| b.created_at_ms.cmp(&a.created_at_ms).then_with(|| b.id.cmp(&a.id)));
    Ok(summaries)
}

/// Insert or update `# Restored-At-Ms: <ms>` inside a backup file's leading
/// comment block without modifying a single byte of the patch body.
fn rewrite_header_with_restored_at(bytes: &[u8], restored_at_ms: u64) -> Result<Vec<u8>, VcsError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| VcsError::new("Discard backup is not valid UTF-8."))?;
    let mut patch_offset = text.len();
    let mut offset = 0usize;
    for chunk in text.split_inclusive('\n') {
        let trimmed = chunk.trim_end_matches(['\r', '\n']);
        if trimmed.starts_with("diff --git ") {
            patch_offset = offset;
            break;
        }
        offset += chunk.len();
    }
    let header_part = &text[..patch_offset];
    let body_part = &bytes[patch_offset..];

    let restored_line = format!("# Restored-At-Ms: {restored_at_ms}");
    let mut new_header = String::with_capacity(header_part.len() + restored_line.len() + 2);
    let mut replaced = false;
    let mut header_lines: Vec<&str> = header_part.lines().collect();
    // Strip trailing blank lines so we insert right at the end of `# ...` comments.
    let mut trailing_blanks = 0usize;
    while header_lines.last().is_some_and(|l| l.is_empty()) {
        header_lines.pop();
        trailing_blanks += 1;
    }
    for line in header_lines {
        if line.starts_with("# Restored-At-Ms:") {
            if !replaced {
                new_header.push_str(&restored_line);
                new_header.push('\n');
                replaced = true;
            }
        } else {
            new_header.push_str(line);
            new_header.push('\n');
        }
    }
    if !replaced {
        new_header.push_str(&restored_line);
        new_header.push('\n');
    }
    for _ in 0..trailing_blanks.max(1) {
        new_header.push('\n');
    }

    let mut out = Vec::with_capacity(new_header.len() + body_part.len());
    out.extend_from_slice(new_header.as_bytes());
    out.extend_from_slice(body_part);
    Ok(out)
}

/// Mark a Tempest discard backup file as restored (`# Restored-At-Ms: <ms>`)
/// atomically without following symlinks and without changing the patch body.
pub fn mark_discard_backup_restored(
    backup_path: &Path,
    restored_at_ms: u64,
) -> Result<(), VcsError> {
    let Some(parent_dir) = backup_path.parent() else {
        return Err(VcsError::new("Discard backup path has no parent directory."));
    };
    let Some(file_name) = backup_path.file_name().and_then(|n| n.to_str()) else {
        return Err(VcsError::new("Discard backup path has an invalid filename."));
    };
    if !is_tempest_backup_filename(file_name) {
        return Err(VcsError::new("Refusing to modify non-Tempest backup file."));
    }

    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::io::Read as _;
        use std::os::fd::{AsRawFd as _, FromRawFd as _};

        let Some(dir_fd) = open_private_backup_dir_existing(parent_dir)? else {
            return Err(VcsError::new("Discard backup directory does not exist."));
        };
        let file_c = CString::new(file_name)
            .map_err(|_| VcsError::new("Backup filename contains a NUL byte."))?;
        let max_bytes = MAX_PATCH_BYTES + 64 * 1024;
        // SAFETY: `dir_fd` and `file_c` are valid; `O_NOFOLLOW | O_NONBLOCK`
        // refuses symlinks and FIFOs.
        let raw_read = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                file_c.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw_read < 0 {
            let err = std::io::Error::last_os_error();
            return Err(VcsError::new(format!(
                "Could not open discard backup {}: {err}",
                backup_path.display()
            )));
        }
        // SAFETY: `raw_read` is a newly opened valid file descriptor.
        let read_file = unsafe { std::fs::File::from_raw_fd(raw_read) };
        let meta = read_file.metadata().map_err(|err| {
            VcsError::new(format!(
                "Could not inspect discard backup {}: {err}",
                backup_path.display()
            ))
        })?;
        if !meta.is_file() {
            return Err(VcsError::new("Discard backup is not a regular file."));
        }
        let mut orig = Vec::new();
        read_file.take(max_bytes + 1).read_to_end(&mut orig).map_err(|err| {
            VcsError::new(format!("Could not read discard backup {}: {err}", backup_path.display()))
        })?;
        if orig.len() as u64 > max_bytes {
            return Err(VcsError::new("Discard backup exceeds maximum supported patch size."));
        }

        let updated = rewrite_header_with_restored_at(&orig, restored_at_ms)?;
        let tmp_name =
            format!(".{file_name}.{}.tmp", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let tmp_c = CString::new(tmp_name.as_str())
            .map_err(|_| VcsError::new("Temp filename contains a NUL byte."))?;
        // SAFETY: `dir_fd` and `tmp_c` are valid.
        let raw_tmp = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                tmp_c.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if raw_tmp < 0 {
            let err = std::io::Error::last_os_error();
            return Err(VcsError::new(format!("Could not create temp backup file: {err}")));
        }
        // SAFETY: `raw_tmp` is a newly opened valid file descriptor.
        let mut tmp_file = unsafe { std::fs::File::from_raw_fd(raw_tmp) };
        let write_res = (|| -> std::io::Result<()> {
            tmp_file.write_all(&updated)?;
            tmp_file.sync_all()?;
            drop(tmp_file);
            // SAFETY: `dir_fd`, `tmp_c`, and `file_c` are valid.
            if unsafe {
                libc::renameat(
                    dir_fd.as_raw_fd(),
                    tmp_c.as_ptr(),
                    dir_fd.as_raw_fd(),
                    file_c.as_ptr(),
                )
            } != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: `dir_fd` is a valid open directory fd.
            if unsafe { libc::fsync(dir_fd.as_raw_fd()) } != 0 {
                let err = std::io::Error::last_os_error();
                if !matches!(err.raw_os_error(), Some(libc::EINVAL | libc::ENOTSUP)) {
                    return Err(err);
                }
            }
            Ok(())
        })();
        if let Err(err) = write_res {
            // SAFETY: `dir_fd` and `tmp_c` are valid.
            unsafe {
                libc::unlinkat(dir_fd.as_raw_fd(), tmp_c.as_ptr(), 0);
            }
            return Err(VcsError::new(format!(
                "Could not mark discard backup {} as restored: {err}",
                backup_path.display()
            )));
        }
        Ok(())
    }

    #[cfg(not(unix))]
    {
        let orig = read_discard_backup_bytes(backup_path)?;
        let updated = rewrite_header_with_restored_at(&orig, restored_at_ms)?;
        let tmp_path = parent_dir
            .join(format!(".{file_name}.{}.tmp", &uuid::Uuid::new_v4().simple().to_string()[..8]));
        let mut tmp_file =
            std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp_path).map_err(
                |err| VcsError::new(format!("Could not create temp backup file: {err}")),
            )?;
        if let Err(err) = tmp_file.write_all(&updated).and_then(|()| tmp_file.sync_all()) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(VcsError::new(format!("Could not write temp backup file: {err}")));
        }
        drop(tmp_file);
        if let Err(err) = std::fs::rename(&tmp_path, backup_path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(VcsError::new(format!(
                "Could not mark discard backup {} as restored: {err}",
                backup_path.display()
            )));
        }
        Ok(())
    }
}

/// Prune old Tempest-created discard backups in `backup_dir` (relative to the
/// verified non-symlink directory handle on Unix), keeping `keep_path` plus at
/// most `MAX_DISCARD_BACKUPS - 1` newer Tempest backups within
/// `MAX_DISCARD_BACKUP_AGE`. Call only after a discard has succeeded.
pub fn prune_discard_backups(backup_dir: &Path, keep_path: &Path) {
    let keep_name = keep_path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let now = SystemTime::now();

    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::fd::AsRawFd as _;

        let Ok(dir_fd) = open_private_backup_dir(backup_dir) else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(backup_dir) else {
            return;
        };
        let mut patches: Vec<(SystemTime, String)> = Vec::new();
        for entry in entries.flatten() {
            let name_os = entry.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            if name == keep_name || !is_tempest_backup_filename(name) {
                continue;
            }
            let Ok(name_c) = CString::new(name) else {
                continue;
            };
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: `dir_fd` and `name_c` are valid; `AT_SYMLINK_NOFOLLOW` never follows symlinks.
            if unsafe {
                libc::fstatat(
                    dir_fd.as_raw_fd(),
                    name_c.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } != 0
            {
                continue;
            }
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
                continue;
            }
            let modified = UNIX_EPOCH
                .checked_add(Duration::from_secs(st.st_mtime.max(0) as u64))
                .unwrap_or(UNIX_EPOCH);
            let created = backup_created_time(name, modified);
            if now.duration_since(created).is_ok_and(|age| age > MAX_DISCARD_BACKUP_AGE) {
                // SAFETY: `dir_fd` and `name_c` are valid.
                unsafe {
                    libc::unlinkat(dir_fd.as_raw_fd(), name_c.as_ptr(), 0);
                }
                continue;
            }
            patches.push((created, name.to_owned()));
        }
        let limit = MAX_DISCARD_BACKUPS.saturating_sub(1);
        if patches.len() > limit {
            patches.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
            for (_, old_name) in patches.into_iter().skip(limit) {
                if let Ok(name_c) = CString::new(old_name) {
                    // SAFETY: `dir_fd` and `name_c` are valid.
                    unsafe {
                        libc::unlinkat(dir_fd.as_raw_fd(), name_c.as_ptr(), 0);
                    }
                }
            }
        }
    }

    #[cfg(not(unix))]
    {
        let Ok(entries) = std::fs::read_dir(backup_dir) else {
            return;
        };
        let mut patches: Vec<(SystemTime, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let name_os = entry.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            if name == keep_name || !is_tempest_backup_filename(name) {
                continue;
            }
            let path = entry.path();
            let modified =
                entry.metadata().and_then(|meta| meta.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
            let created = backup_created_time(name, modified);
            if now.duration_since(created).is_ok_and(|age| age > MAX_DISCARD_BACKUP_AGE) {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            patches.push((created, path));
        }
        let limit = MAX_DISCARD_BACKUPS.saturating_sub(1);
        if patches.len() > limit {
            patches.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
            for (_, old) in patches.into_iter().skip(limit) {
                let _ = std::fs::remove_file(old);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;
    use crate::config::PathResolver;
    use crate::vcs::Tool;
    use crate::vcs::git_changes::{GitChanges, HunkActionRequest};

    struct ScratchRepo {
        dir: tempfile::TempDir,
        backups: tempfile::TempDir,
        tool: Tool,
    }

    impl ScratchRepo {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let backups = tempfile::tempdir().unwrap();
            let repo = Self { dir, backups, tool: Tool::new("git", None, PathResolver::default()) };
            repo.git(&["init", "-q", "-b", "main"]);
            repo.git(&["config", "user.name", "Tester"]);
            repo.git(&["config", "user.email", "t@example.com"]);
            repo.git(&["config", "commit.gpgsign", "false"]);
            repo.git(&["config", "core.autocrlf", "false"]);
            repo
        }

        fn git(&self, args: &[&str]) -> String {
            let done =
                Command::new("git").args(args).current_dir(self.dir.path()).output().unwrap();
            assert!(
                done.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
            String::from_utf8_lossy(&done.stdout).into_owned()
        }

        fn git_raw(&self, args: &[&str]) -> Vec<u8> {
            let done =
                Command::new("git").args(args).current_dir(self.dir.path()).output().unwrap();
            assert!(
                done.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
            done.stdout
        }

        fn write_bytes(&self, rel: &str, bytes: &[u8]) {
            let full = self.dir.path().join(rel);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(full, bytes).unwrap();
        }

        fn read_bytes(&self, rel: &str) -> Vec<u8> {
            std::fs::read(self.dir.path().join(rel)).unwrap()
        }

        fn read_index_bytes(&self, rel: &str) -> Vec<u8> {
            self.git_raw(&["show", &format!(":{rel}")])
        }

        fn commit_all(&self, msg: &str) {
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "-m", msg]);
        }

        fn changes(&self) -> GitChanges<'_> {
            GitChanges::new(&self.tool, self.dir.path())
        }

        fn apply_backup(&self, backup: &Path) {
            let done = Command::new("git")
                .args(["apply", "--whitespace=nowarn", &backup.to_string_lossy()])
                .current_dir(self.dir.path())
                .output()
                .unwrap();
            assert!(
                done.status.success(),
                "git apply backup failed: {}",
                String::from_utf8_lossy(&done.stderr)
            );
        }
    }

    fn numbered(count: usize) -> String {
        (1..=count).map(|i| format!("line {i}\n")).collect()
    }

    #[test]
    fn stage_unstage_and_discard_individual_hunks_with_backup_recovery() {
        let repo = ScratchRepo::new();
        let base = numbered(25);
        repo.write_bytes("file.txt", base.as_bytes());
        repo.commit_all("initial");

        // Edit two well-separated hunks (around line 2 and line 22).
        let edited =
            base.replace("line 2\n", "line TWO\n").replace("line 22\n", "line TWENTY-TWO\n");
        repo.write_bytes("file.txt", edited.as_bytes());

        let changes = repo.changes();
        let patch = changes.file_patch("file.txt", None, false, false).unwrap();
        assert_eq!(patch.hunks.len(), 2);

        // Stage ONLY hunk 1 (line 22).
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "file.txt",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 1,
                selected_lines: None,
                action: HunkAction::Stage,
                expected_fingerprint: &patch.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();

        let staged_text = String::from_utf8(repo.read_index_bytes("file.txt")).unwrap();
        assert!(staged_text.contains("line 2\n"));
        assert!(staged_text.contains("line TWENTY-TWO\n"));
        assert!(!staged_text.contains("line TWO\n"));

        // Unstaged diff now has only hunk 0 (line 2).
        let remaining = changes.file_patch("file.txt", None, false, false).unwrap();
        assert_eq!(remaining.hunks.len(), 1);
        assert!(repo.git(&["diff", "--", "file.txt"]).contains("+line TWO"));
        assert!(!repo.git(&["diff", "--", "file.txt"]).contains("TWENTY-TWO"));

        // Discard remaining unstaged hunk (line 2), leaving staged hunk 22 untouched!
        let disc = changes
            .apply_hunk_action(&HunkActionRequest {
                path: "file.txt",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Discard,
                expected_fingerprint: &remaining.fingerprint,
                backup_dir: Some(repo.backups.path()),
                worktree_label: "test",
            })
            .unwrap();
        let backup = disc.backup_path.expect("backup saved");
        assert!(backup.exists());
        assert_eq!((disc.added, disc.removed), (1, 1));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&backup).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let after_discard = String::from_utf8(repo.read_bytes("file.txt")).unwrap();
        assert!(after_discard.contains("line 2\n"));
        assert!(after_discard.contains("line TWENTY-TWO\n"));
        assert!(repo.git(&["diff", "--", "file.txt"]).is_empty());

        // Restore discarded hunk from backup patch!
        repo.apply_backup(&backup);
        assert_eq!(repo.read_bytes("file.txt"), edited.as_bytes());

        // Unstage the staged hunk (line 22) without disturbing working tree!
        let staged_patch = changes.file_patch("file.txt", None, true, false).unwrap();
        assert_eq!(staged_patch.hunks.len(), 1);
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "file.txt",
                old_path: None,
                staged: true,
                untracked: false,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Unstage,
                expected_fingerprint: &staged_patch.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        assert!(repo.git(&["diff", "--cached", "--", "file.txt"]).is_empty());
        assert_eq!(repo.read_bytes("file.txt"), edited.as_bytes());
    }

    #[test]
    fn partial_line_stage_unstage_and_discard_round_trip() {
        let repo = ScratchRepo::new();
        repo.write_bytes("f.txt", b"ctx1\nrem1\nrem2\nctx2\n");
        repo.commit_all("init");
        repo.write_bytes("f.txt", b"ctx1\nadd1\nadd2\nctx2\n");

        let changes = repo.changes();
        let patch = changes.file_patch("f.txt", None, false, false).unwrap();
        let PatchHunkKind::Content { lines, .. } = &patch.hunks[0].kind else {
            panic!("expected content hunk");
        };
        // Lines: 0=ctx1, 1=-rem1, 2=-rem2, 3=+add1, 4=+add2, 5=ctx2
        let rem1_ix = lines.iter().position(|l| l.raw_text == "rem1").unwrap();
        let add2_ix = lines.iter().position(|l| l.raw_text == "add2").unwrap();
        let sel: BTreeSet<usize> = [rem1_ix, add2_ix].into_iter().collect();

        // Stage ONLY -rem1 (row 0) and +add2 (row 1): row 0 removes `rem1`
        // (dropping unselected `+add1`), while row 1 keeps unselected `rem2`
        // and inserts `+add2` in row 1's position.
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "f.txt",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: Some(&sel),
                action: HunkAction::Stage,
                expected_fingerprint: &patch.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        assert_eq!(repo.read_index_bytes("f.txt"), b"ctx1\nrem2\nadd2\nctx2\n");

        // Now unstage ONLY +add2 from the staged diff (leaving -rem1 staged!).
        let staged = changes.file_patch("f.txt", None, true, false).unwrap();
        let PatchHunkKind::Content { lines: slines, .. } = &staged.hunks[0].kind else {
            panic!("expected content hunk");
        };
        let staged_add2 = slines.iter().position(|l| l.raw_text == "add2").unwrap();
        let sel_unstage: BTreeSet<usize> = [staged_add2].into_iter().collect();
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "f.txt",
                old_path: None,
                staged: true,
                untracked: false,
                hunk_index: 0,
                selected_lines: Some(&sel_unstage),
                action: HunkAction::Unstage,
                expected_fingerprint: &staged.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        assert_eq!(repo.read_index_bytes("f.txt"), b"ctx1\nrem2\nctx2\n");

        // Now discard ONLY +add1 from working tree (keeping +add2 on disk!).
        let unstaged = changes.file_patch("f.txt", None, false, false).unwrap();
        let PatchHunkKind::Content { lines: ulines, .. } = &unstaged.hunks[0].kind else {
            panic!("expected content hunk");
        };
        let add1_ix = ulines.iter().position(|l| l.raw_text == "add1").unwrap();
        let sel_disc: BTreeSet<usize> = [add1_ix].into_iter().collect();
        let res = changes
            .apply_hunk_action(&HunkActionRequest {
                path: "f.txt",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: Some(&sel_disc),
                action: HunkAction::Discard,
                expected_fingerprint: &unstaged.fingerprint,
                backup_dir: Some(repo.backups.path()),
                worktree_label: "test",
            })
            .unwrap();
        assert_eq!(repo.read_bytes("f.txt"), b"ctx1\nadd2\nctx2\n");
        // Backup restores +add1!
        repo.apply_backup(res.backup_path.as_deref().unwrap());
        assert_eq!(repo.read_bytes("f.txt"), b"ctx1\nadd1\nadd2\nctx2\n");

        // Also verify Reverse in-place replacement of the SECOND pair in a 2-line block!
        repo.git(&["reset", "-q"]);
        repo.write_bytes("f.txt", b"ctx1\nadd1\nadd2\nctx2\n");
        let u2 = changes.file_patch("f.txt", None, false, false).unwrap();
        let PatchHunkKind::Content { lines: u2lines, .. } = &u2.hunks[0].kind else {
            panic!("expected content hunk");
        };
        let rem2_ix = u2lines.iter().position(|l| l.raw_text == "rem2").unwrap();
        let add2_ix2 = u2lines.iter().position(|l| l.raw_text == "add2").unwrap();
        let sel_pair2: BTreeSet<usize> = [rem2_ix, add2_ix2].into_iter().collect();
        let res2 = changes
            .apply_hunk_action(&HunkActionRequest {
                path: "f.txt",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: Some(&sel_pair2),
                action: HunkAction::Discard,
                expected_fingerprint: &u2.fingerprint,
                backup_dir: Some(repo.backups.path()),
                worktree_label: "test",
            })
            .unwrap();
        // add1 stays ahead of restored rem2!
        assert_eq!(repo.read_bytes("f.txt"), b"ctx1\nadd1\nrem2\nctx2\n");
        repo.apply_backup(res2.backup_path.as_deref().unwrap());
        assert_eq!(repo.read_bytes("f.txt"), b"ctx1\nadd1\nadd2\nctx2\n");
    }

    #[test]
    fn untracked_file_intent_to_add_partial_stage_unstage_and_discard() {
        let repo = ScratchRepo::new();
        repo.write_bytes("base.txt", b"base\n");
        repo.commit_all("init");

        repo.write_bytes("new.txt", b"alpha\nbeta\ngamma\n");
        let changes = repo.changes();
        let patch = changes.file_patch("new.txt", None, false, true).unwrap();
        assert!(patch.is_new_file);
        assert_eq!(patch.hunks.len(), 1);

        // Partial stage line 1 ("beta") via intent-to-add.
        let sel: BTreeSet<usize> = [1].into_iter().collect();
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "new.txt",
                old_path: None,
                staged: false,
                untracked: true,
                hunk_index: 0,
                selected_lines: Some(&sel),
                action: HunkAction::Stage,
                expected_fingerprint: &patch.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        assert_eq!(repo.read_index_bytes("new.txt"), b"beta\n");
        assert_eq!(repo.read_bytes("new.txt"), b"alpha\nbeta\ngamma\n");

        // Stage the remaining lines, then partially unstage "alpha" from staged new file.
        changes.stage(&["new.txt".to_owned()]).unwrap();
        let staged = changes.file_patch("new.txt", None, true, false).unwrap();
        let sel0: BTreeSet<usize> = [0].into_iter().collect();
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "new.txt",
                old_path: None,
                staged: true,
                untracked: false,
                hunk_index: 0,
                selected_lines: Some(&sel0),
                action: HunkAction::Unstage,
                expected_fingerprint: &staged.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        assert_eq!(repo.read_index_bytes("new.txt"), b"beta\ngamma\n");

        // Unstage the remaining whole hunk -> file returns to untracked!
        let staged2 = changes.file_patch("new.txt", None, true, false).unwrap();
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "new.txt",
                old_path: None,
                staged: true,
                untracked: false,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Unstage,
                expected_fingerprint: &staged2.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        assert!(changes.status().unwrap().files.iter().any(|f| f.path == "new.txt" && !f.staged));
        assert!(repo.git(&["diff", "--cached"]).is_empty());

        // Partial discard on untracked file: remove only "beta".
        let unt = changes.file_patch("new.txt", None, false, true).unwrap();
        let res_part = changes
            .apply_hunk_action(&HunkActionRequest {
                path: "new.txt",
                old_path: None,
                staged: false,
                untracked: true,
                hunk_index: 0,
                selected_lines: Some(&sel),
                action: HunkAction::Discard,
                expected_fingerprint: &unt.fingerprint,
                backup_dir: Some(repo.backups.path()),
                worktree_label: "test",
            })
            .unwrap();
        assert_eq!(repo.read_bytes("new.txt"), b"alpha\ngamma\n");
        repo.apply_backup(res_part.backup_path.as_deref().unwrap());
        assert_eq!(repo.read_bytes("new.txt"), b"alpha\nbeta\ngamma\n");

        // Full discard of untracked file deletes it, and backup recreates it!
        let unt2 = changes.file_patch("new.txt", None, false, true).unwrap();
        let res_all = changes
            .apply_hunk_action(&HunkActionRequest {
                path: "new.txt",
                old_path: None,
                staged: false,
                untracked: true,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Discard,
                expected_fingerprint: &unt2.fingerprint,
                backup_dir: Some(repo.backups.path()),
                worktree_label: "test",
            })
            .unwrap();
        assert!(!repo.dir.path().join("new.txt").exists());
        repo.apply_backup(res_all.backup_path.as_deref().unwrap());
        assert_eq!(repo.read_bytes("new.txt"), b"alpha\nbeta\ngamma\n");
    }

    #[test]
    fn deleted_file_whole_and_partial_stage_unstage_and_discard() {
        let repo = ScratchRepo::new();
        repo.write_bytes("gone.txt", b"a\nb\nc\n");
        repo.commit_all("init");
        std::fs::remove_file(repo.dir.path().join("gone.txt")).unwrap();

        let changes = repo.changes();
        let patch = changes.file_patch("gone.txt", None, false, false).unwrap();
        assert!(patch.is_deleted_file);

        // Partial stage deletion of line 1 ("b") only -> index keeps "a\nc\n"!
        let sel1: BTreeSet<usize> = [1].into_iter().collect();
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "gone.txt",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: Some(&sel1),
                action: HunkAction::Stage,
                expected_fingerprint: &patch.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        assert_eq!(repo.read_index_bytes("gone.txt"), b"a\nc\n");

        // Stage the remaining deletion -> file deleted from index.
        let patch2 = changes.file_patch("gone.txt", None, false, false).unwrap();
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "gone.txt",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Stage,
                expected_fingerprint: &patch2.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        let staged_del = changes.file_patch("gone.txt", None, true, false).unwrap();
        assert!(staged_del.is_deleted_file);

        // Unstage whole deletion -> index restored to "a\nb\nc\n".
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "gone.txt",
                old_path: None,
                staged: true,
                untracked: false,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Unstage,
                expected_fingerprint: &staged_del.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        assert_eq!(repo.read_index_bytes("gone.txt"), b"a\nb\nc\n");

        // Partial discard of unstaged deletion (restore lines 0 and 2 -> "a\nc\n" on disk).
        let unstaged_del = changes.file_patch("gone.txt", None, false, false).unwrap();
        let sel02: BTreeSet<usize> = [0, 2].into_iter().collect();
        let res = changes
            .apply_hunk_action(&HunkActionRequest {
                path: "gone.txt",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: Some(&sel02),
                action: HunkAction::Discard,
                expected_fingerprint: &unstaged_del.fingerprint,
                backup_dir: Some(repo.backups.path()),
                worktree_label: "test",
            })
            .unwrap();
        assert_eq!(repo.read_bytes("gone.txt"), b"a\nc\n");
        // Backup re-deletes the restored file!
        repo.apply_backup(res.backup_path.as_deref().unwrap());
        assert!(!repo.dir.path().join("gone.txt").exists());
    }

    #[test]
    fn renamed_file_partial_hunk_unstage_and_pure_rename_unstage() {
        let repo = ScratchRepo::new();
        let base = numbered(25);
        repo.write_bytes("old.txt", base.as_bytes());
        repo.commit_all("init");

        repo.git(&["mv", "old.txt", "new.txt"]);
        let edited =
            base.replace("line 2\n", "line TWO\n").replace("line 22\n", "line TWENTY-TWO\n");
        repo.write_bytes("new.txt", edited.as_bytes());
        repo.git(&["add", "new.txt"]);

        let changes = repo.changes();
        let staged = changes.file_patch("new.txt", Some("old.txt"), true, false).unwrap();
        assert!(staged.is_renamed);
        assert_eq!(staged.hunks.len(), 2);

        // Unstage hunk 0 (line 2) -> rename stays staged, hunk 1 stays staged, hunk 0 moves to unstaged!
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "new.txt",
                old_path: Some("old.txt"),
                staged: true,
                untracked: false,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Unstage,
                expected_fingerprint: &staged.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        let index_text = String::from_utf8(repo.read_index_bytes("new.txt")).unwrap();
        assert!(index_text.contains("line 2\n"));
        assert!(index_text.contains("line TWENTY-TWO\n"));
        assert!(repo.git(&["diff", "--", "new.txt"]).contains("+line TWO"));

        // Unstage hunk 1 too -> now 100% pure rename with 1 Rename hunk, unstage it -> back to old.txt!
        let staged2 = changes.file_patch("new.txt", Some("old.txt"), true, false).unwrap();
        assert_eq!(staged2.hunks.len(), 1);
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "new.txt",
                old_path: Some("old.txt"),
                staged: true,
                untracked: false,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Unstage,
                expected_fingerprint: &staged2.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        let pure = changes.file_patch("new.txt", Some("old.txt"), true, false).unwrap();
        assert_eq!(pure.hunks.len(), 1);
        assert!(matches!(pure.hunks[0].kind, PatchHunkKind::Rename { .. }));
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "new.txt",
                old_path: Some("old.txt"),
                staged: true,
                untracked: false,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Unstage,
                expected_fingerprint: &pure.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        assert!(repo.git(&["diff", "--cached"]).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn mode_change_independent_of_content_and_discard_backup() {
        use std::os::unix::fs::PermissionsExt as _;
        let repo = ScratchRepo::new();
        repo.write_bytes("run.sh", b"#!/bin/sh\necho one\n");
        repo.commit_all("init");

        std::fs::set_permissions(
            repo.dir.path().join("run.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        repo.write_bytes("run.sh", b"#!/bin/sh\necho two\n");

        let changes = repo.changes();
        let patch = changes.file_patch("run.sh", None, false, false).unwrap();
        assert_eq!(patch.hunks.len(), 2);
        assert!(matches!(patch.hunks[0].kind, PatchHunkKind::ModeChange { .. }));
        assert!(matches!(patch.hunks[1].kind, PatchHunkKind::Content { .. }));

        // Stage ONLY the content hunk -> mode change stays unstaged!
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "run.sh",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 1,
                selected_lines: None,
                action: HunkAction::Stage,
                expected_fingerprint: &patch.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        let mode_only = changes.file_patch("run.sh", None, false, false).unwrap();
        assert_eq!(mode_only.hunks.len(), 1);
        assert!(matches!(mode_only.hunks[0].kind, PatchHunkKind::ModeChange { .. }));

        // Discard the mode change -> file goes back to 644, backup restores 755!
        let res = changes
            .apply_hunk_action(&HunkActionRequest {
                path: "run.sh",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Discard,
                expected_fingerprint: &mode_only.fingerprint,
                backup_dir: Some(repo.backups.path()),
                worktree_label: "test",
            })
            .unwrap();
        assert_eq!(
            std::fs::metadata(repo.dir.path().join("run.sh")).unwrap().permissions().mode() & 0o111,
            0
        );
        repo.apply_backup(res.backup_path.as_deref().unwrap());
        assert_ne!(
            std::fs::metadata(repo.dir.path().join("run.sh")).unwrap().permissions().mode() & 0o111,
            0
        );
    }

    #[test]
    fn no_trailing_newline_and_crlf_preserve_exact_bytes() {
        let repo = ScratchRepo::new();
        // 1. No trailing newline: adding a line after EOF line without newline.
        repo.write_bytes("nonl.txt", b"a\nb");
        repo.write_bytes("crlf.txt", b"one\r\ntwo\r\nthree\r\nfour\r\n");
        repo.commit_all("init");

        repo.write_bytes("nonl.txt", b"a\nb\nc\n");
        let changes = repo.changes();
        let p_nonl = changes.file_patch("nonl.txt", None, false, false).unwrap();
        let PatchHunkKind::Content { lines, .. } = &p_nonl.hunks[0].kind else {
            panic!("expected content hunk");
        };
        // Select ONLY +c (unselected -b has no newline -> fixup must split -b/+b so result is "a\nb\nc\n", NOT "a\nbc\n"!).
        let c_ix = lines.iter().position(|l| l.raw_text == "c").unwrap();
        let sel_c: BTreeSet<usize> = [c_ix].into_iter().collect();
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "nonl.txt",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: Some(&sel_c),
                action: HunkAction::Stage,
                expected_fingerprint: &p_nonl.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        assert_eq!(repo.read_index_bytes("nonl.txt"), b"a\nb\nc\n");

        // 2. CRLF file: partial stage, unstage, discard + backup preserve \r\n!
        repo.write_bytes("crlf.txt", b"one\r\nTWO\r\nTHREE\r\nfour\r\n");
        let p_crlf = changes.file_patch("crlf.txt", None, false, false).unwrap();
        let PatchHunkKind::Content { lines: clines, .. } = &p_crlf.hunks[0].kind else {
            panic!("expected content hunk");
        };
        let rem_two = clines.iter().position(|l| l.display_text() == "two").unwrap();
        let add_two = clines.iter().position(|l| l.display_text() == "TWO").unwrap();
        let sel_two: BTreeSet<usize> = [rem_two, add_two].into_iter().collect();
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "crlf.txt",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: Some(&sel_two),
                action: HunkAction::Stage,
                expected_fingerprint: &p_crlf.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        assert_eq!(repo.read_index_bytes("crlf.txt"), b"one\r\nTWO\r\nthree\r\nfour\r\n");

        // Discard remaining CRLF change (three -> THREE) and restore from backup!
        let p_crlf2 = changes.file_patch("crlf.txt", None, false, false).unwrap();
        let res = changes
            .apply_hunk_action(&HunkActionRequest {
                path: "crlf.txt",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Discard,
                expected_fingerprint: &p_crlf2.fingerprint,
                backup_dir: Some(repo.backups.path()),
                worktree_label: "test",
            })
            .unwrap();
        assert_eq!(repo.read_bytes("crlf.txt"), b"one\r\nTWO\r\nthree\r\nfour\r\n");
        repo.apply_backup(res.backup_path.as_deref().unwrap());
        assert_eq!(repo.read_bytes("crlf.txt"), b"one\r\nTWO\r\nTHREE\r\nfour\r\n");
    }

    #[test]
    fn binary_files_are_refused_clearly() {
        let repo = ScratchRepo::new();
        repo.write_bytes("img.bin", &[0, 1, 2, 3, 255, 0, 10]);
        repo.commit_all("init");
        repo.write_bytes("img.bin", &[0, 9, 8, 7, 255, 0, 10]);
        repo.write_bytes("new.bin", &[0, 0, 1, 2]);

        let changes = repo.changes();
        let p_mod = changes.file_patch("img.bin", None, false, false).unwrap();
        assert!(p_mod.is_binary);
        assert!(p_mod.hunks.is_empty());
        let err = changes
            .apply_hunk_action(&HunkActionRequest {
                path: "img.bin",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Stage,
                expected_fingerprint: &p_mod.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap_err();
        assert_eq!(err, HunkActionError::BinaryFile);

        let p_new = changes.file_patch("new.bin", None, false, true).unwrap();
        assert!(p_new.is_binary);
    }

    #[test]
    fn stale_diff_is_refused_without_mutating_repo_or_leaving_backup() {
        let repo = ScratchRepo::new();
        repo.write_bytes("f.txt", b"one\ntwo\nthree\n");
        repo.commit_all("init");
        repo.write_bytes("f.txt", b"one\nTWO\nthree\n");

        let changes = repo.changes();
        let shown = changes.file_patch("f.txt", None, false, false).unwrap();

        // File changes on disk after the diff was displayed.
        repo.write_bytes("f.txt", b"one\nCHANGED_EXTERNALLY\nthree\n");

        let err = changes
            .apply_hunk_action(&HunkActionRequest {
                path: "f.txt",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Discard,
                expected_fingerprint: &shown.fingerprint,
                backup_dir: Some(repo.backups.path()),
                worktree_label: "test",
            })
            .unwrap_err();
        assert_eq!(err, HunkActionError::StaleDiff);
        assert_eq!(repo.read_bytes("f.txt"), b"one\nCHANGED_EXTERNALLY\nthree\n");
        assert_eq!(std::fs::read_dir(repo.backups.path()).unwrap().count(), 0);

        // Untracked file staged externally also refuses stale stage without `add -N`.
        repo.write_bytes("u.txt", b"hello\n");
        let unt = changes.file_patch("u.txt", None, false, true).unwrap();
        repo.git(&["add", "u.txt"]);
        let err_unt = changes
            .apply_hunk_action(&HunkActionRequest {
                path: "u.txt",
                old_path: None,
                staged: false,
                untracked: true,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Stage,
                expected_fingerprint: &unt.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap_err();
        assert_eq!(err_unt, HunkActionError::StaleDiff);
    }

    #[test]
    fn special_filenames_and_path_traversal_safety() {
        let repo = ScratchRepo::new();
        let names = ["draft[1].txt", "a b.txt", "a\tb.txt", "café.txt", "q\"uote.txt"];
        for name in names {
            repo.write_bytes(name, b"one\ntwo\n");
        }
        repo.commit_all("init");
        for name in names {
            repo.write_bytes(name, b"one\nTWO\n");
        }

        let changes = repo.changes();
        for name in names {
            let patch = changes.file_patch(name, None, false, false).unwrap();
            assert_eq!(patch.hunks.len(), 1, "failed to parse {name:?}");
            changes
                .apply_hunk_action(&HunkActionRequest {
                    path: name,
                    old_path: None,
                    staged: false,
                    untracked: false,
                    hunk_index: 0,
                    selected_lines: None,
                    action: HunkAction::Stage,
                    expected_fingerprint: &patch.fingerprint,
                    backup_dir: None,
                    worktree_label: "test",
                })
                .unwrap();
            assert_eq!(repo.read_index_bytes(name), b"one\nTWO\n", "{name:?}");
        }

        // Path traversal is refused.
        assert!(changes.file_patch("../outside.txt", None, false, true).is_err());
        assert!(changes.file_patch("/etc/passwd", None, false, true).is_err());
    }

    #[test]
    fn discard_backup_pruning_caps_count_and_preserves_foreign_files() {
        let dir = tempfile::tempdir().unwrap();
        // A foreign .patch file must never be touched by Tempest's pruning.
        let foreign = dir.path().join("user-notes.patch");
        std::fs::write(&foreign, b"do not delete\n").unwrap();

        let mut last = PathBuf::new();
        for i in 0..55 {
            last =
                save_discard_backup(dir.path(), "/ws", "a.txt", format!("patch {i}\n").as_bytes())
                    .unwrap();
        }
        // `save_discard_backup` alone does not prune until discard succeeds.
        let before_prune = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(before_prune, 56);

        prune_discard_backups(dir.path(), &last);
        assert!(foreign.exists(), "foreign .patch file must survive pruning");
        assert!(last.exists(), "most recent backup must survive pruning");
        let tempest_count = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_str().is_some_and(is_tempest_backup_filename))
            .count();
        assert!(tempest_count <= MAX_DISCARD_BACKUPS, "tempest_count={tempest_count}");
    }

    #[test]
    fn discard_keeps_backup_on_ambiguous_apply_failure_and_prunes_only_on_success() {
        use crate::diff_comments::ContainedFileBytes;
        use crate::vcs::Output;
        use crate::vcs::git_changes::{GitHost, LocalGit};

        struct FailAfterApplyHost {
            inner: LocalGit,
        }

        impl GitHost for FailAfterApplyHost {
            fn run_git(&self, args: &[&str]) -> Result<Output, VcsError> {
                self.inner.run_git(args)
            }

            fn run_git_raw_bounded(
                &self,
                args: &[&str],
                max_bytes: u64,
            ) -> Result<(i32, Vec<u8>, String), VcsError> {
                self.inner.run_git_raw_bounded(args, max_bytes)
            }

            fn run_git_with_stdin(&self, args: &[&str], stdin: &[u8]) -> Result<Output, VcsError> {
                // Apply the reverse patch on disk, then simulate a transport
                // failure (e.g. SSH disconnect) before returning.
                let _ = self.inner.run_git_with_stdin(args, stdin)?;
                Err(VcsError::new("connection reset by peer"))
            }

            fn read_file(&self, relative: &str) -> Option<String> {
                self.inner.read_file(relative)
            }

            fn read_working_file_checked(
                &self,
                relative: &str,
                max_bytes: u64,
            ) -> Result<ContainedFileBytes, VcsError> {
                self.inner.read_working_file_checked(relative, max_bytes)
            }

            fn remove_file(&self, relative: &str) -> Result<(), VcsError> {
                self.inner.remove_file(relative)
            }
        }

        let repo = ScratchRepo::new();
        repo.write_bytes("f.txt", b"one\ntwo\nthree\n");
        repo.commit_all("init");
        repo.write_bytes("f.txt", b"one\nCHANGED\nthree\n");

        // Pre-populate 55 old backups to confirm failed discards do not prune.
        for i in 0..55 {
            save_discard_backup(
                repo.backups.path(),
                "/ws",
                "old.txt",
                format!("old {i}\n").as_bytes(),
            )
            .unwrap();
        }
        let count_before = std::fs::read_dir(repo.backups.path()).unwrap().count();
        assert_eq!(count_before, 55);

        let local_git = LocalGit::new(repo.tool.clone(), repo.dir.path().to_path_buf());
        let flaky = FailAfterApplyHost { inner: local_git };
        let changes = GitChanges::on_host(&flaky);
        let patch = changes.file_patch("f.txt", None, false, false).unwrap();

        let err = changes
            .apply_hunk_action(&HunkActionRequest {
                path: "f.txt",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Discard,
                expected_fingerprint: &patch.fingerprint,
                backup_dir: Some(repo.backups.path()),
                worktree_label: "ssh://box/repo",
            })
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("connection reset by peer"), "msg={msg}");
        assert!(msg.contains("backup kept at "), "msg={msg}");

        // Working tree was already reverted by the simulated ambiguous apply.
        assert_eq!(repo.read_bytes("f.txt"), b"one\ntwo\nthree\n");
        // No pruning occurred and the newly written backup survived.
        assert_eq!(std::fs::read_dir(repo.backups.path()).unwrap().count(), 56);

        // Extract the backup path from the error and confirm it restores the lost edit.
        let backup_path_str = msg.split("backup kept at ").nth(1).unwrap().trim_end_matches(')');
        let backup_path = Path::new(backup_path_str);
        assert!(backup_path.exists());
        let backup_text = std::fs::read_to_string(backup_path).unwrap();
        assert!(!backup_text.contains("ssh 'box'"), "must not guess ssh <alias>: {backup_text}");
        repo.git(&["apply", backup_path_str]);
        assert_eq!(repo.read_bytes("f.txt"), b"one\nCHANGED\nthree\n");
    }

    #[test]
    fn non_utf8_added_and_deleted_bytes_are_refused_without_corruption() {
        let repo = ScratchRepo::new();
        // (a) Untracked non-UTF-8 file (Latin-1 `café`).
        repo.write_bytes("latin_new.txt", b"caf\xe9\nline2\n");
        let changes = repo.changes();
        let p_new = changes.file_patch("latin_new.txt", None, false, true).unwrap();
        assert!(p_new.is_non_utf8);
        assert!(p_new.hunks.is_empty());
        let err = changes
            .apply_hunk_action(&HunkActionRequest {
                path: "latin_new.txt",
                old_path: None,
                staged: false,
                untracked: true,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Stage,
                expected_fingerprint: &p_new.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap_err();
        assert_eq!(err, HunkActionError::NonUtf8File);

        // (b) Tracked UTF-8 file with a non-UTF-8 line added.
        repo.write_bytes("tracked.txt", b"hello\nworld\n");
        repo.commit_all("init");
        repo.write_bytes("tracked.txt", b"hello\ncaf\xe9\nworld\n");
        let p_add = changes.file_patch("tracked.txt", None, false, false).unwrap();
        assert!(p_add.is_non_utf8);
        assert_eq!(
            changes
                .apply_hunk_action(&HunkActionRequest {
                    path: "tracked.txt",
                    old_path: None,
                    staged: false,
                    untracked: false,
                    hunk_index: 0,
                    selected_lines: None,
                    action: HunkAction::Stage,
                    expected_fingerprint: &p_add.fingerprint,
                    backup_dir: None,
                    worktree_label: "test",
                })
                .unwrap_err(),
            HunkActionError::NonUtf8File
        );
        assert_eq!(repo.read_index_bytes("tracked.txt"), b"hello\nworld\n");

        // (c) Tracked non-UTF-8 file with a non-UTF-8 line deleted.
        repo.write_bytes("latin_del.txt", b"top\ncaf\xe9\nbottom\n");
        repo.commit_all("commit latin");
        repo.write_bytes("latin_del.txt", b"top\nbottom\n");
        let p_del = changes.file_patch("latin_del.txt", None, false, false).unwrap();
        assert!(p_del.is_non_utf8);
        assert_eq!(
            changes
                .apply_hunk_action(&HunkActionRequest {
                    path: "latin_del.txt",
                    old_path: None,
                    staged: false,
                    untracked: false,
                    hunk_index: 0,
                    selected_lines: None,
                    action: HunkAction::Discard,
                    expected_fingerprint: &p_del.fingerprint,
                    backup_dir: Some(repo.backups.path()),
                    worktree_label: "test",
                })
                .unwrap_err(),
            HunkActionError::NonUtf8File
        );
        assert_eq!(repo.read_bytes("latin_del.txt"), b"top\nbottom\n");
    }

    #[test]
    fn untracked_partial_stage_fails_atomically_when_competing_client_stages_file() {
        let repo = ScratchRepo::new();
        repo.write_bytes("seed.txt", b"seed\n");
        repo.commit_all("init");

        repo.write_bytes("fresh.txt", b"line1\nline2\nline3\n");
        let changes = repo.changes();
        let untracked = changes.file_patch("fresh.txt", None, false, true).unwrap();
        let built =
            build_patch(&untracked, 0, Some(&BTreeSet::from([0])), HunkAction::Stage).unwrap();
        let patch_str = std::str::from_utf8(&built.bytes).unwrap();
        assert!(patch_str.contains("new file mode 100644\n--- /dev/null\n+++ b/fresh.txt\n"));

        // Another client stages a different version of `fresh.txt` before our
        // `git apply --cached` runs.
        repo.write_bytes("fresh.txt", b"competing_client_content\n");
        repo.git(&["add", "fresh.txt"]);

        // Applying our atomic `new file mode` patch fails closed without
        // removing the competing client's staged entry.
        let out = repo
            .tool
            .output_with_env_and_stdin(
                &["apply", "--whitespace=nowarn", "--cached"],
                repo.dir.path(),
                &[],
                &built.bytes,
            )
            .unwrap();
        assert_ne!(out.code, 0, "competing new-file patch must fail");
        assert_eq!(repo.read_index_bytes("fresh.txt"), b"competing_client_content\n");
    }

    #[test]
    fn quoted_unicode_and_tab_paths_do_not_collide() {
        let repo = ScratchRepo::new();
        let utf8_name = "caf\u{00e9}\t1.txt";
        let mojibake_name = "caf\u{00c3}\u{00a9}\t1.txt";
        repo.write_bytes(utf8_name, b"one\ntwo\n");
        repo.write_bytes(mojibake_name, b"alpha\nbeta\n");
        repo.commit_all("init");

        repo.write_bytes(utf8_name, b"one\nTWO\n");
        repo.write_bytes(mojibake_name, b"alpha\nBETA\n");

        let changes = repo.changes();
        let patch = changes.file_patch(utf8_name, None, false, false).unwrap();
        assert_eq!(patch.hunks.len(), 1);
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: utf8_name,
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Stage,
                expected_fingerprint: &patch.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();

        assert_eq!(repo.read_index_bytes(utf8_name), b"one\nTWO\n");
        assert_eq!(repo.read_index_bytes(mojibake_name), b"alpha\nbeta\n");

        // Unstage cleanly as well.
        let staged = changes.file_patch(utf8_name, None, true, false).unwrap();
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: utf8_name,
                old_path: None,
                staged: true,
                untracked: false,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Unstage,
                expected_fingerprint: &staged.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        assert_eq!(repo.read_index_bytes(utf8_name), b"one\ntwo\n");
    }

    #[cfg(unix)]
    #[test]
    fn working_file_replaced_with_symlink_or_fifo_is_refused_at_action_time() {
        use std::os::unix::fs::symlink;

        let repo = ScratchRepo::new();
        let secret_dir = tempfile::tempdir().unwrap();
        let secret = secret_dir.path().join("secret.txt");
        std::fs::write(&secret, b"TOP_SECRET\n").unwrap();

        // Tracked file modified, then swapped for an external symlink before action.
        repo.write_bytes("a.txt", b"one\ntwo\n");
        repo.commit_all("init");
        repo.write_bytes("a.txt", b"one\nTWO\n");

        let changes = repo.changes();
        let shown = changes.file_patch("a.txt", None, false, false).unwrap();
        std::fs::remove_file(repo.dir.path().join("a.txt")).unwrap();
        symlink(&secret, repo.dir.path().join("a.txt")).unwrap();

        assert!(changes.file_patch("a.txt", None, false, false).is_err());
        assert!(
            changes
                .apply_hunk_action(&HunkActionRequest {
                    path: "a.txt",
                    old_path: None,
                    staged: false,
                    untracked: false,
                    hunk_index: 0,
                    selected_lines: None,
                    action: HunkAction::Discard,
                    expected_fingerprint: &shown.fingerprint,
                    backup_dir: Some(repo.backups.path()),
                    worktree_label: "test",
                })
                .is_err()
        );
        assert_eq!(std::fs::read(&secret).unwrap(), b"TOP_SECRET\n");

        // Untracked FIFO must be rejected immediately without blocking.
        let fifo_path = repo.dir.path().join("pipe.fifo");
        let fifo_c = std::ffi::CString::new(fifo_path.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        let fifo_err = changes.file_patch("pipe.fifo", None, false, true).unwrap_err();
        assert!(fifo_err.0.contains("non-regular"), "err={fifo_err}");
    }

    #[test]
    fn oversized_staged_addition_tracked_deletion_and_row_cap_are_rejected() {
        let repo = ScratchRepo::new();
        repo.write_bytes("seed.txt", b"seed\n");
        repo.commit_all("init");

        // (a) > 2 MiB staged addition.
        let big = vec![b'a'; (MAX_PATCH_BYTES as usize) + 64 * 1024];
        repo.write_bytes("big.txt", &big);
        repo.git(&["add", "big.txt"]);
        let changes = repo.changes();
        assert!(changes.file_patch("big.txt", None, true, false).is_err());

        // (b) > 2 MiB tracked deletion.
        repo.commit_all("commit big");
        std::fs::remove_file(repo.dir.path().join("big.txt")).unwrap();
        assert!(changes.file_patch("big.txt", None, false, false).is_err());

        // (c) > MAX_PATCH_ROWS lines (< 2 MiB raw bytes) staged addition.
        let many_lines = "x\n".repeat(MAX_PATCH_ROWS + 500);
        repo.write_bytes("many.txt", many_lines.as_bytes());
        repo.git(&["add", "many.txt"]);
        let err = changes.file_patch("many.txt", None, true, false).unwrap_err();
        assert!(err.0.contains("too large"), "err={err}");
    }

    #[cfg(unix)]
    #[test]
    fn discard_backup_dir_symlink_is_refused_without_touching_victim() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let root = tempfile::tempdir().unwrap();
        let victim = root.path().join("victim");
        std::fs::create_dir(&victim).unwrap();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let victim_file = victim.join("1000-victim-deadbeef.patch");
        std::fs::write(&victim_file, b"precious\n").unwrap();

        let symlink_backups = root.path().join("discard-backups");
        symlink(&victim, &symlink_backups).unwrap();

        let err = save_discard_backup(&symlink_backups, "/ws", "a.txt", b"patch\n").unwrap_err();
        assert!(err.0.contains("symbolic link"), "err={err}");
        let mode = std::fs::metadata(&victim).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "victim directory permissions must remain untouched");
        assert!(victim_file.exists(), "victim file must remain untouched");

        // Pruning on a symlinked backup dir is also a no-op.
        prune_discard_backups(&symlink_backups, &symlink_backups.join("none.patch"));
        assert!(victim_file.exists());
    }

    #[test]
    fn partial_eof_selection_does_not_emit_invalid_mid_hunk_no_newline() {
        let repo = ScratchRepo::new();
        repo.write_bytes("eof.txt", b"a\nb\n");
        repo.commit_all("init");
        // Replace both lines with a single line lacking a trailing newline.
        repo.write_bytes("eof.txt", b"x");

        let changes = repo.changes();
        let patch = changes.file_patch("eof.txt", None, false, false).unwrap();
        assert_eq!(patch.hunks.len(), 1);
        // Lines in hunk: 0: `-a`, 1: `-b`, 2: `+x` (no newline).
        // Selecting `-a` (0) and `+x` (2), leaving `b` unselected, must emit
        // `-a`, `+x`, ` b` (all with newlines) and stage cleanly as `"x\nb\n"`.
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "eof.txt",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: Some(&BTreeSet::from([0, 2])),
                action: HunkAction::Stage,
                expected_fingerprint: &patch.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        assert_eq!(repo.read_index_bytes("eof.txt"), b"x\nb\n");
        assert_eq!(repo.read_bytes("eof.txt"), b"x");

        // Reverse discard selecting `-a` (0) and `+x` (2) on `"a\nb\n"` -> `"x"`
        // also produces a valid reverse patch.
        repo.git(&["reset", "--hard", "HEAD"]);
        repo.write_bytes("eof.txt", b"x");
        let patch2 = changes.file_patch("eof.txt", None, false, false).unwrap();
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "eof.txt",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: Some(&BTreeSet::from([0, 2])),
                action: HunkAction::Discard,
                expected_fingerprint: &patch2.fingerprint,
                backup_dir: Some(repo.backups.path()),
                worktree_label: "test",
            })
            .unwrap();
        assert_eq!(repo.read_bytes("eof.txt"), b"a\n");
    }

    #[test]
    fn merge_conflict_file_is_detected_and_refused_cleanly() {
        let repo = ScratchRepo::new();
        repo.write_bytes("c.txt", b"line1\nline2\n");
        repo.commit_all("base");
        repo.git(&["checkout", "-b", "other"]);
        repo.write_bytes("c.txt", b"line1\nfrom_other\n");
        repo.commit_all("other change");
        repo.git(&["checkout", "-"]);
        repo.write_bytes("c.txt", b"line1\nfrom_main\n");
        repo.commit_all("main change");

        // Trigger a real merge conflict (nonzero exit is expected).
        let merge_out = repo.tool.output(&["merge", "other"], repo.dir.path()).unwrap();
        assert_ne!(merge_out.code, 0);

        let changes = repo.changes();
        let patch = changes.file_patch("c.txt", None, false, false).unwrap();
        assert!(patch.is_conflict);
        assert!(patch.hunks.is_empty());
        let err = changes
            .apply_hunk_action(&HunkActionRequest {
                path: "c.txt",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Stage,
                expected_fingerprint: &patch.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap_err();
        assert_eq!(err, HunkActionError::MergeConflict);
    }

    #[test]
    fn status_omits_non_utf8_paths_without_aliasing_fffd_sibling() {
        use crate::vcs::git_changes::parse_status_z_bytes;

        // Raw NUL-delimited `git status --porcelain=v2 -z` output containing:
        // 1. An invalid-UTF-8 modified file `bad\xff.txt`
        // 2. A valid-UTF-8 sibling `bad\u{FFFD}.txt`
        // 3. A rename whose new path is invalid UTF-8 (must still consume origPath!)
        // 4. A rename whose origPath is invalid UTF-8
        // 5. A normal trailing modified file `after.txt` (proving stream alignment)
        let mut raw = Vec::new();
        raw.extend_from_slice(b"# branch.head main\0");
        raw.extend_from_slice(b"1 .M N... 100644 100644 100644 0000 0000 bad\xff.txt\0");
        raw.extend_from_slice(
            "1 .M N... 100644 100644 100644 0000 0000 bad\u{fffd}.txt\0".as_bytes(),
        );
        raw.extend_from_slice(
            b"2 R. N... 100644 100644 100644 0000 0000 R100 inv\xfe.txt\0valid_orig.txt\0",
        );
        raw.extend_from_slice(
            b"2 R. N... 100644 100644 100644 0000 0000 R100 valid_new.txt\0inv\xfe_orig.txt\0",
        );
        raw.extend_from_slice(b"1 .M N... 100644 100644 100644 0000 0000 after.txt\0");

        let status = parse_status_z_bytes(&raw);
        let paths: Vec<&str> = status.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["bad\u{fffd}.txt", "after.txt"]);

        // Also round-trip the real valid U+FFFD filename through a scratch git repo.
        let repo = ScratchRepo::new();
        let valid_fffd = "bad\u{fffd}.txt";
        repo.write_bytes(valid_fffd, b"one\ntwo\n");
        repo.commit_all("init");
        repo.write_bytes(valid_fffd, b"one\nTWO\n");
        let changes = repo.changes();
        let live_status = changes.status().unwrap();
        assert_eq!(live_status.files.len(), 1);
        assert_eq!(live_status.files[0].path, valid_fffd);
        let patch = changes.file_patch(valid_fffd, None, false, false).unwrap();
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: valid_fffd,
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Stage,
                expected_fingerprint: &patch.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        assert_eq!(repo.read_index_bytes(valid_fffd), b"one\nTWO\n");
    }

    #[test]
    fn separated_replacement_pairs_preserve_exact_row_order() {
        let repo = ScratchRepo::new();
        repo.write_bytes("rows.txt", b"old1\nold2\nold3\n");
        repo.commit_all("init");
        repo.write_bytes("rows.txt", b"new1\nnew2\nnew3\n");

        let changes = repo.changes();
        let patch = changes.file_patch("rows.txt", None, false, false).unwrap();
        // Hunk lines: 0:-old1, 1:-old2, 2:-old3, 3:+new1, 4:+new2, 5:+new3.
        // Select rows 1 and 3 (leaving middle row 2 unselected).
        let sel = BTreeSet::from([0, 2, 3, 5]);
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "rows.txt",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: Some(&sel),
                action: HunkAction::Stage,
                expected_fingerprint: &patch.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        assert_eq!(repo.read_index_bytes("rows.txt"), b"new1\nold2\nnew3\n");
        assert_eq!(repo.read_bytes("rows.txt"), b"new1\nnew2\nnew3\n");

        // Now reset, stage all 3 rows, and unstage rows 1 and 3: middle row `new2` stays in place.
        repo.git(&["add", "rows.txt"]);
        let staged = changes.file_patch("rows.txt", None, true, false).unwrap();
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "rows.txt",
                old_path: None,
                staged: true,
                untracked: false,
                hunk_index: 0,
                selected_lines: Some(&sel),
                action: HunkAction::Unstage,
                expected_fingerprint: &staged.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        assert_eq!(repo.read_index_bytes("rows.txt"), b"old1\nnew2\nold3\n");

        // Now reset index to HEAD, discard rows 1 and 3 from working tree, and verify backup recovery.
        repo.git(&["reset", "-q", "HEAD"]);
        let unstaged = changes.file_patch("rows.txt", None, false, false).unwrap();
        let res = changes
            .apply_hunk_action(&HunkActionRequest {
                path: "rows.txt",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: Some(&sel),
                action: HunkAction::Discard,
                expected_fingerprint: &unstaged.fingerprint,
                backup_dir: Some(repo.backups.path()),
                worktree_label: "test",
            })
            .unwrap();
        assert_eq!(repo.read_bytes("rows.txt"), b"old1\nnew2\nold3\n");
        changes.restore_discard_backup(res.backup_path.as_deref().unwrap()).unwrap();
        assert_eq!(repo.read_bytes("rows.txt"), b"new1\nnew2\nnew3\n");
    }

    #[test]
    fn untracked_files_respect_gitattributes_eol_clean_filter_and_nodiff() {
        let repo = ScratchRepo::new();
        repo.write_bytes(
            ".gitattributes",
            b"*.eol text eol=lf\n*.flt filter=myclean\n*.nodiff -diff\n",
        );
        repo.commit_all("attributes");
        repo.git(&["config", "filter.myclean.clean", "tr a-z A-Z"]);

        let changes = repo.changes();

        // (a) `text eol=lf`: untracked CRLF file stages LF into index (matching `git add`),
        // while keeping exact CRLF in working tree and discard backups.
        repo.write_bytes("notes.eol", b"one\r\ntwo\r\n");
        let p_eol = changes.file_patch("notes.eol", None, false, true).unwrap();
        assert!(p_eol.clean_eol_lf);
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "notes.eol",
                old_path: None,
                staged: false,
                untracked: true,
                hunk_index: 0,
                selected_lines: Some(&BTreeSet::from([0])),
                action: HunkAction::Stage,
                expected_fingerprint: &p_eol.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        assert_eq!(repo.read_index_bytes("notes.eol"), b"one\n");
        assert_eq!(repo.read_bytes("notes.eol"), b"one\r\ntwo\r\n");

        // (b) Clean filter: refused cleanly as whole-file-only so raw bytes never bypass the filter.
        repo.write_bytes("secret.flt", b"hello\n");
        let p_flt = changes.file_patch("secret.flt", None, false, true).unwrap();
        assert!(p_flt.whole_file_only_reason.is_some());
        let err_flt = changes
            .apply_hunk_action(&HunkActionRequest {
                path: "secret.flt",
                old_path: None,
                staged: false,
                untracked: true,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Stage,
                expected_fingerprint: &p_flt.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap_err();
        assert!(matches!(err_flt, HunkActionError::WholeFileOnly(_)), "err={err_flt}");

        // (c) `-diff`: valid UTF-8 untracked file treated as binary (whole-file only).
        repo.write_bytes("plain.nodiff", b"hello world\n");
        let p_nodiff = changes.file_patch("plain.nodiff", None, false, true).unwrap();
        assert!(p_nodiff.is_binary);
        assert_eq!(
            changes
                .apply_hunk_action(&HunkActionRequest {
                    path: "plain.nodiff",
                    old_path: None,
                    staged: false,
                    untracked: true,
                    hunk_index: 0,
                    selected_lines: None,
                    action: HunkAction::Stage,
                    expected_fingerprint: &p_nodiff.fingerprint,
                    backup_dir: None,
                    worktree_label: "test",
                })
                .unwrap_err(),
            HunkActionError::BinaryFile
        );
    }

    #[test]
    fn restore_command_uses_verified_ssh_target_never_alias() {
        let backup = Path::new("/tmp/my backups/123-a-deadbeef.patch");
        let ssh_cmd = format_restore_command(
            Some(&RestoreTarget::Ssh {
                target: "deploy@build.example.com:2222".to_owned(),
                remote_root: "/srv/my app".to_owned(),
                machine_id: Some("core-123".to_owned()),
            }),
            "ssh://build-box/srv/my app",
            backup,
        );
        assert!(
            ssh_cmd.contains("ssh -p '2222' -- 'deploy@build.example.com'"),
            "ssh_cmd={ssh_cmd}"
        );
        assert!(!ssh_cmd.contains("build-box"), "must not use alias: {ssh_cmd}");

        let via_cmd = format_restore_command(
            Some(&RestoreTarget::HerdrMachine {
                machine: "box".to_owned(),
                remote_root: "/tmp/repo".to_owned(),
                machine_id: Some("core-456".to_owned()),
            }),
            "ssh://box/tmp/repo",
            backup,
        );
        assert!(!via_cmd.contains("ssh 'box'"), "via_cmd={via_cmd}");

        let unsafe_target_cmd = format_restore_command(
            Some(&RestoreTarget::Ssh {
                target: "-oProxyCommand=evil".to_owned(),
                remote_root: "/srv/app".to_owned(),
                machine_id: None,
            }),
            "ssh://box/srv/app",
            backup,
        );
        assert!(!unsafe_target_cmd.starts_with("ssh "), "unsafe_target_cmd={unsafe_target_cmd}");
    }

    #[test]
    fn stale_rename_query_does_not_match_unrelated_source_file() {
        let repo = ScratchRepo::new();
        repo.write_bytes("a.txt", b"one\ntwo\n");
        repo.commit_all("init");

        // Index has an independent staged modification to `a.txt` (no rename to `b.txt`).
        repo.write_bytes("a.txt", b"one\nTWO\n");
        repo.git(&["add", "a.txt"]);

        let changes = repo.changes();
        // Simulate a stale UI query for an earlier rename `a.txt -> b.txt`.
        let patch = changes.file_patch("b.txt", Some("a.txt"), true, false).unwrap();
        assert!(patch.hunks.is_empty(), "must not match unrelated a.txt section");
        assert_eq!(patch.path, "b.txt");
    }

    #[cfg(unix)]
    #[test]
    fn group_execute_only_untracked_file_stays_100644() {
        use std::os::unix::fs::PermissionsExt as _;
        let repo = ScratchRepo::new();
        repo.write_bytes("seed.txt", b"seed\n");
        repo.commit_all("init");

        repo.write_bytes("grp_exec.sh", b"#!/bin/sh\necho hi\n");
        std::fs::set_permissions(
            repo.dir.path().join("grp_exec.sh"),
            std::fs::Permissions::from_mode(0o650),
        )
        .unwrap();
        repo.write_bytes("owner_exec.sh", b"#!/bin/sh\necho hi\n");
        std::fs::set_permissions(
            repo.dir.path().join("owner_exec.sh"),
            std::fs::Permissions::from_mode(0o744),
        )
        .unwrap();

        let changes = repo.changes();
        let grp = changes.file_patch("grp_exec.sh", None, false, true).unwrap();
        let owner = changes.file_patch("owner_exec.sh", None, false, true).unwrap();
        assert_eq!(grp.file_mode.as_deref(), Some("100644"));
        assert_eq!(owner.file_mode.as_deref(), Some("100755"));
    }

    #[test]
    fn unequal_block_uses_split_alignment_for_stage_discard_and_backup() {
        let repo = ScratchRepo::new();
        repo.write_bytes("bump.rs", b"let count = 1;\n");
        repo.commit_all("init");
        // Insert a comment ABOVE the modified line (the exact split-alignment case).
        repo.write_bytes("bump.rs", b"// bump\nlet count = 2;\n");

        let changes = repo.changes();
        let patch = changes.file_patch("bump.rs", None, false, false).unwrap();
        // Hunk lines: 0:`-let count = 1;`, 1:`+// bump`, 2:`+let count = 2;`
        // Split view aligns row 0 = (None, `// bump`), row 1 = (`let count = 1;`, `let count = 2;`).
        // Selecting both sides of the matched count row (0 and 2) and discarding
        // MUST put `let count = 1;` BELOW the retained `// bump` comment!
        let sel = BTreeSet::from([0, 2]);
        let res = changes
            .apply_hunk_action(&HunkActionRequest {
                path: "bump.rs",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: Some(&sel),
                action: HunkAction::Discard,
                expected_fingerprint: &patch.fingerprint,
                backup_dir: Some(repo.backups.path()),
                worktree_label: "test",
            })
            .unwrap();
        assert_eq!(repo.read_bytes("bump.rs"), b"// bump\nlet count = 1;\n");

        // Restoring the discard backup puts back `// bump\nlet count = 2;\n`.
        changes.restore_discard_backup(res.backup_path.as_deref().unwrap()).unwrap();
        assert_eq!(repo.read_bytes("bump.rs"), b"// bump\nlet count = 2;\n");

        // Staging both sides of the matched count row (leaving `// bump` unstaged)
        // stages ONLY `let count = 2;\n` into the index.
        let patch2 = changes.file_patch("bump.rs", None, false, false).unwrap();
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "bump.rs",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: Some(&sel),
                action: HunkAction::Stage,
                expected_fingerprint: &patch2.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        assert_eq!(repo.read_index_bytes("bump.rs"), b"let count = 2;\n");
    }

    #[test]
    fn untracked_clean_conversion_matches_git_hash_object_and_rejects_ident() {
        let repo = ScratchRepo::new();
        repo.write_bytes(".gitattributes", b"*.eol text eol=lf\n*.id ident\n");
        repo.commit_all("attrs");
        repo.git(&["config", "core.autocrlf", "true"]);

        let changes = repo.changes();

        // (a) Lone CR + CRLF under `core.autocrlf=true`: Git's automatic text
        // heuristic preserves the raw CRLFs; partial staging MUST match Git's
        // filtered hash byte-for-byte instead of stripping `\r`.
        let mixed = b"first\rseparator\r\nlast\r\n";
        repo.write_bytes("mixed.txt", mixed);
        let expected_mixed_hash = repo
            .tool
            .output_with_env_and_stdin(
                &["hash-object", "--stdin", "--path=mixed.txt"],
                repo.dir.path(),
                &[],
                mixed,
            )
            .unwrap()
            .stdout
            .trim()
            .to_owned();
        let p_mixed = changes.file_patch("mixed.txt", None, false, true).unwrap();
        assert!(!p_mixed.clean_eol_lf, "Git preserves CRLF when lone CR is present");
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "mixed.txt",
                old_path: None,
                staged: false,
                untracked: true,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Stage,
                expected_fingerprint: &p_mixed.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        let staged_mixed_hash = repo.git(&["rev-parse", ":mixed.txt"]).trim().to_owned();
        assert_eq!(staged_mixed_hash, expected_mixed_hash);

        // (b) Normal CRLF with `text eol=lf`: staged object hash matches Git's filtered hash.
        let crlf = b"alpha\r\nbeta\r\n";
        repo.write_bytes("norm.eol", crlf);
        let expected_crlf_hash = repo
            .tool
            .output_with_env_and_stdin(
                &["hash-object", "--stdin", "--path=norm.eol"],
                repo.dir.path(),
                &[],
                crlf,
            )
            .unwrap()
            .stdout
            .trim()
            .to_owned();
        let p_crlf = changes.file_patch("norm.eol", None, false, true).unwrap();
        assert!(p_crlf.clean_eol_lf);
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "norm.eol",
                old_path: None,
                staged: false,
                untracked: true,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Stage,
                expected_fingerprint: &p_crlf.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap();
        let staged_crlf_hash = repo.git(&["rev-parse", ":norm.eol"]).trim().to_owned();
        assert_eq!(staged_crlf_hash, expected_crlf_hash);

        // (c) `ident` attribute: refused as WholeFileOnly.
        repo.write_bytes("tag.id", b"$Id: deadbeef$\n");
        let p_id = changes.file_patch("tag.id", None, false, true).unwrap();
        assert!(p_id.whole_file_only_reason.is_some());
        let err_id = changes
            .apply_hunk_action(&HunkActionRequest {
                path: "tag.id",
                old_path: None,
                staged: false,
                untracked: true,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Stage,
                expected_fingerprint: &p_id.fingerprint,
                backup_dir: None,
                worktree_label: "test",
            })
            .unwrap_err();
        assert!(matches!(err_id, HunkActionError::WholeFileOnly(_)), "err={err_id}");
    }

    #[test]
    fn multi_block_alignment_budget_exhaustion_matches_displayed_split_pairs() {
        let repo = ScratchRepo::new();
        // Build an earlier hunk with 25 long similar changed lines (~100 tokens
        // each -> 25 * 100 * 100 = 250,000 > 200,000 MAX_DIFF_WORK) followed by
        // enough context to start a second hunk containing the unequal block
        // `"let count = 1;"` -> `"// bump\nlet count = 2;"`.
        let mut old_text = String::new();
        let mut new_text = String::new();
        // Drive the shared 200,000-unit alignment budget below 10 units across
        // earlier blocks so the final hunk falls back to positional pairing.
        let long_prefix: String = (0..25).map(|t| format!("t{t} ")).collect();
        for i in 0..90 {
            old_text.push_str(&format!("{long_prefix}old{i}\n"));
            new_text.push_str(&format!("{long_prefix}new{i}\n"));
        }
        for i in 0..8 {
            let ctx = format!("sep_a_{i}\n");
            old_text.push_str(&ctx);
            new_text.push_str(&ctx);
        }
        for i in 0..150 {
            old_text.push_str(&format!("aa bb cc dd ee old{i}\n"));
            new_text.push_str(&format!("aa bb cc dd ee new{i}\n"));
        }
        for i in 0..8 {
            let ctx = format!("sep_b_{i}\n");
            old_text.push_str(&ctx);
            new_text.push_str(&ctx);
        }
        for i in 0..50 {
            old_text.push_str(&format!("x old{i}\n"));
            new_text.push_str(&format!("x new{i}\n"));
        }
        for i in 0..10 {
            let ctx = format!("context_line_{i}\n");
            old_text.push_str(&ctx);
            new_text.push_str(&ctx);
        }
        old_text.push_str("let count = 1;\n");
        new_text.push_str("// bump\nlet count = 2;\n");

        repo.write_bytes("budget.rs", old_text.as_bytes());
        repo.commit_all("init");
        repo.write_bytes("budget.rs", new_text.as_bytes());

        let changes = repo.changes();
        let patch = changes.file_patch("budget.rs", None, false, false).unwrap();
        let target_hunk = patch.hunks.len() - 1;
        assert!(target_hunk >= 1);

        // Confirm the full-file split display fell back to positional pairing
        // in the final hunk because earlier hunks exhausted the 200,000-unit
        // alignment budget: row 0 of the change block pairs (`let count = 1;`,
        // `// bump`), and row 1 pairs (`None`, `let count = 2;`).
        let (rows, row_meta) = to_diff_rows(&patch);
        let pair_indices = diff::side_by_side_indexed(&rows);
        let split_meta = split_row_meta(&row_meta, &pair_indices);
        let PatchHunkKind::Content { lines: h_lines, .. } = &patch.hunks[target_hunk].kind else {
            panic!("expected content hunk");
        };
        let rem_count1 = h_lines.iter().position(|l| l.raw_text == "let count = 1;").unwrap();
        let add_bump = h_lines.iter().position(|l| l.raw_text == "// bump").unwrap();
        let displayed_first_pair =
            split_meta.iter().find_map(|m| match *m {
                SplitRowMeta::Pair {
                    hunk_index, left_line: Some((l, true)), right_line, ..
                } if hunk_index == target_hunk => Some((l, right_line.map(|(r, _)| r))),
                _ => None,
            });
        assert_eq!(
            displayed_first_pair,
            Some((rem_count1, Some(add_bump))),
            "earlier hunks must exhaust full-file alignment budget so target hunk pairs positionally"
        );

        // Discarding ONLY `-let count = 1;` (paired visually with `// bump` at
        // the top of the block!) MUST follow the exact displayed positional
        // pairing and restore `let count = 1;` ABOVE `// bump` (matching what
        // the user sees on screen, not a separate per-block budget!).
        let sel = BTreeSet::from([rem_count1]);
        changes
            .apply_hunk_action(&HunkActionRequest {
                path: "budget.rs",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: target_hunk,
                selected_lines: Some(&sel),
                action: HunkAction::Discard,
                expected_fingerprint: &patch.fingerprint,
                backup_dir: Some(repo.backups.path()),
                worktree_label: "test",
            })
            .unwrap();
        let after = String::from_utf8(repo.read_bytes("budget.rs")).unwrap();
        assert!(
            after.ends_with("let count = 1;\n// bump\nlet count = 2;\n"),
            "after tail={:?}",
            &after[after.len().saturating_sub(80)..]
        );
    }

    #[test]
    fn list_restore_mark_and_refuse_stale_discard_backups() {
        let repo = ScratchRepo::new();
        repo.write_bytes("alpha.txt", b"one\ntwo\nthree\nfour\n");
        repo.write_bytes("beta.txt", b"a\nb\n");
        repo.commit_all("init");

        let wt_label = repo.dir.path().to_string_lossy().into_owned();
        let changes = repo.changes();

        // Discard a change in alpha.txt
        repo.write_bytes("alpha.txt", b"one\nTWO_MOD\nthree\nfour\n");
        let patch1 = changes.file_patch("alpha.txt", None, false, false).unwrap();
        let res1 = changes
            .apply_hunk_action(&HunkActionRequest {
                path: "alpha.txt",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Discard,
                expected_fingerprint: &patch1.fingerprint,
                backup_dir: Some(repo.backups.path()),
                worktree_label: &wt_label,
            })
            .unwrap();
        let backup1 = res1.backup_path.unwrap();
        assert_eq!(repo.read_bytes("alpha.txt"), b"one\ntwo\nthree\nfour\n");

        // Ensure a distinct timestamp for the second backup.
        std::thread::sleep(Duration::from_millis(5));
        repo.write_bytes("beta.txt", b"a\nB_MOD\n");
        let patch2 = changes.file_patch("beta.txt", None, false, false).unwrap();
        let res2 = changes
            .apply_hunk_action(&HunkActionRequest {
                path: "beta.txt",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Discard,
                expected_fingerprint: &patch2.fingerprint,
                backup_dir: Some(repo.backups.path()),
                worktree_label: &wt_label,
            })
            .unwrap();
        let backup2 = res2.backup_path.unwrap();

        // Save a backup for another worktree; it must not appear when filtered.
        let other_patch = b"diff --git a/other.txt b/other.txt\n--- a/other.txt\n+++ b/other.txt\n@@ -1 +1 @@\n-x\n+y\n";
        let _other = save_discard_backup(
            repo.backups.path(),
            "/some/other/worktree",
            "other.txt",
            other_patch,
        )
        .unwrap();

        // List backups for this worktree: newest first (`beta.txt`, then `alpha.txt`).
        let listed = list_discard_backups(repo.backups.path(), Some(&wt_label)).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].file_path, "beta.txt");
        assert_eq!(listed[0].added, 1);
        assert_eq!(listed[0].removed, 1);
        assert!(listed[0].restored_at_ms.is_none());
        assert!(listed[0].preview.contains("+B_MOD"));
        assert_eq!(listed[1].file_path, "alpha.txt");

        // Restore beta.txt -> working tree updated, backup kept and marked restored.
        let restored =
            changes.restore_discard_backup_for_worktree(&backup2, Some(&wt_label)).unwrap();
        assert_eq!(restored.file_path, "beta.txt");
        assert_eq!(repo.read_bytes("beta.txt"), b"a\nB_MOD\n");
        assert!(backup2.exists(), "restored backup must be kept until pruned");

        let listed_after = list_discard_backups(repo.backups.path(), Some(&wt_label)).unwrap();
        assert_eq!(listed_after[0].id, listed[0].id, "restoring must keep newest-first order");
        assert!(
            listed_after[0].restored_at_ms.is_some(),
            "restored backup must be marked restored"
        );

        // Worktree mismatch is refused before touching the working tree.
        let mismatch = changes
            .restore_discard_backup_for_worktree(&backup1, Some("/wrong/worktree"))
            .unwrap_err();
        assert!(matches!(mismatch, RestoreDiscardError::WorktreeMismatch { .. }));

        // Edit alpha.txt with newer work -> restoring backup1 must refuse cleanly
        // without modifying or partially applying over newer edits.
        repo.write_bytes("alpha.txt", b"one\nNEWER_EDIT\nthree\nfour\n");
        let stale_err =
            changes.restore_discard_backup_for_worktree(&backup1, Some(&wt_label)).unwrap_err();
        assert!(
            matches!(stale_err, RestoreDiscardError::DoesNotApply { .. }),
            "expected DoesNotApply, got {stale_err:?}"
        );
        assert_eq!(
            repo.read_bytes("alpha.txt"),
            b"one\nNEWER_EDIT\nthree\nfour\n",
            "newer edits must not be overwritten or partially patched"
        );
    }

    #[cfg(unix)]
    #[test]
    fn wholly_discarded_untracked_file_restores_private_unix_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let repo = ScratchRepo::new();
        repo.write_bytes("base.txt", b"init\n");
        repo.commit_all("init");

        let wt_label = repo.dir.path().to_string_lossy().into_owned();
        repo.write_bytes("secret.env", b"API_KEY=supersecret\n");
        std::fs::set_permissions(
            repo.dir.path().join("secret.env"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();

        let changes = repo.changes();
        let patch = changes.file_patch("secret.env", None, false, true).unwrap();
        assert_eq!(patch.untracked_unix_mode, Some(0o600));

        let res = changes
            .apply_hunk_action(&HunkActionRequest {
                path: "secret.env",
                old_path: None,
                staged: false,
                untracked: true,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Discard,
                expected_fingerprint: &patch.fingerprint,
                backup_dir: Some(repo.backups.path()),
                worktree_label: &wt_label,
            })
            .unwrap();
        assert!(!repo.dir.path().join("secret.env").exists());
        let backup = res.backup_path.unwrap();

        let listed = list_discard_backups(repo.backups.path(), Some(&wt_label)).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].original_mode, Some(0o600));
        assert!(listed[0].is_new_file);

        // Restore must bring the file back WITH mode 0600, not 0644!
        let restored =
            changes.restore_discard_backup_for_worktree(&backup, Some(&wt_label)).unwrap();
        assert_eq!(restored.mode_restored, Some(0o600));
        assert_eq!(repo.read_bytes("secret.env"), b"API_KEY=supersecret\n");
        let mode =
            std::fs::metadata(repo.dir.path().join("secret.env")).unwrap().permissions().mode()
                & 0o777;
        assert_eq!(mode, 0o600, "restored untracked file must keep its original 0600 mode");

        // Trying to restore again when the file now exists must refuse cleanly without overwriting.
        repo.write_bytes("secret.env", b"API_KEY=newer\n");
        let err =
            changes.restore_discard_backup_for_worktree(&backup, Some(&wt_label)).unwrap_err();
        assert!(matches!(err, RestoreDiscardError::DoesNotApply { .. }));
        assert_eq!(repo.read_bytes("secret.env"), b"API_KEY=newer\n");
    }

    #[cfg(unix)]
    #[test]
    fn restore_refuses_symlinked_backup_dir_missing_worktree_and_modified_backup() {
        let repo = ScratchRepo::new();
        repo.write_bytes("file.txt", b"one\ntwo\n");
        repo.commit_all("init");
        repo.write_bytes("file.txt", b"one\nTWO\n");

        let wt_label = repo.dir.path().to_string_lossy().into_owned();
        let changes = repo.changes();
        let patch = changes.file_patch("file.txt", None, false, false).unwrap();
        let discard = changes
            .apply_hunk_action(&HunkActionRequest {
                path: "file.txt",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: None,
                action: HunkAction::Discard,
                expected_fingerprint: &patch.fingerprint,
                backup_dir: Some(repo.backups.path()),
                worktree_label: &wt_label,
            })
            .unwrap();
        let backup_path = discard.backup_path.unwrap();
        let filename = backup_path.file_name().unwrap().to_str().unwrap().to_owned();
        let original_sha = discard.patch_sha256.unwrap();

        // 1. Replacing the backup directory with a symlink must be refused on restore.
        let sym_parent = tempfile::tempdir().unwrap();
        let sym_dir = sym_parent.path().join("linked-backups");
        std::os::unix::fs::symlink(repo.backups.path(), &sym_dir).unwrap();
        let sym_err = changes
            .restore_discard_backup_checked(
                &sym_dir,
                &filename,
                Some(&wt_label),
                Some(&original_sha),
            )
            .unwrap_err();
        assert!(
            matches!(&sym_err, RestoreDiscardError::Vcs(err) if err.0.contains("symbolic link")),
            "expected symlink refusal for symlinked backup dir, got {sym_err:?}"
        );
        assert_eq!(repo.read_bytes("file.txt"), b"one\ntwo\n");

        // 2. A backup missing its `# Worktree:` header must NOT match a worktree filter
        //    in `list_discard_backups` AND must be refused by `restore_discard_backup_checked`.
        //    First verify a production-shaped filename WITH `# Worktree:` DOES appear.
        let raw = std::fs::read_to_string(&backup_path).unwrap();
        let no_wt_name = "1700000000001-nowt-deadbeef.patch";
        let no_wt_path = repo.backups.path().join(no_wt_name);
        std::fs::write(&no_wt_path, &raw).unwrap();
        let listed_with_wt = list_discard_backups(repo.backups.path(), Some(&wt_label)).unwrap();
        assert!(
            listed_with_wt.iter().any(|b| b.id == no_wt_name),
            "production-shaped backup WITH # Worktree: header must appear in worktree listing"
        );
        let stripped: String =
            raw.lines().filter(|l| !l.starts_with("# Worktree:")).collect::<Vec<_>>().join("\n")
                + "\n";
        std::fs::write(&no_wt_path, &stripped).unwrap();
        let listed = list_discard_backups(repo.backups.path(), Some(&wt_label)).unwrap();
        assert!(
            !listed.iter().any(|b| b.id == no_wt_name),
            "backup without # Worktree: header must be excluded from worktree listing"
        );
        let no_wt_err = changes
            .restore_discard_backup_checked(repo.backups.path(), no_wt_name, Some(&wt_label), None)
            .unwrap_err();
        assert!(
            matches!(no_wt_err, RestoreDiscardError::InvalidBackup(_)),
            "backup without # Worktree: must be refused when worktree is checked: {no_wt_err:?}"
        );
        std::fs::remove_file(&no_wt_path).unwrap();

        // 3. Header-only tampering (changing `# Original-Mode:` or `# Machine-Id:`
        //    without touching the patch body) MUST invalidate the digest (`BackupChanged`),
        //    while marking `# Restored-At:` leaves the digest valid.
        let header_tampered = format!("# Machine-Id: forged-core-id\n{raw}");
        std::fs::write(&backup_path, &header_tampered).unwrap();
        let mid_err = changes
            .restore_discard_backup_checked(
                repo.backups.path(),
                &filename,
                Some(&wt_label),
                Some(&original_sha),
            )
            .unwrap_err();
        assert!(
            matches!(mid_err, RestoreDiscardError::BackupChanged),
            "header-only Machine-Id tamper must return BackupChanged, got {mid_err:?}"
        );
        let mode_tampered = format!("# Original-Mode: 0777\n{raw}");
        std::fs::write(&backup_path, &mode_tampered).unwrap();
        let mode_err = changes
            .restore_discard_backup_checked(
                repo.backups.path(),
                &filename,
                Some(&wt_label),
                Some(&original_sha),
            )
            .unwrap_err();
        assert!(
            matches!(mode_err, RestoreDiscardError::BackupChanged),
            "header-only Original-Mode tamper must return BackupChanged, got {mode_err:?}"
        );
        assert_eq!(repo.read_bytes("file.txt"), b"one\ntwo\n");

        // 4. Tampering with the backup patch body after listing/preview must be refused
        //    with `BackupChanged` without modifying the working tree.
        let tampered = raw.replace("+TWO", "+TAMPERED");
        std::fs::write(&backup_path, tampered).unwrap();
        let changed_err = changes
            .restore_discard_backup_checked(
                repo.backups.path(),
                &filename,
                Some(&wt_label),
                Some(&original_sha),
            )
            .unwrap_err();
        assert!(
            matches!(changed_err, RestoreDiscardError::BackupChanged),
            "expected BackupChanged after backup modification, got {changed_err:?}"
        );
        assert_eq!(
            repo.read_bytes("file.txt"),
            b"one\ntwo\n",
            "tampered backup must not modify working tree"
        );
    }

    #[cfg(unix)]
    #[test]
    fn exclusive_restore_refuses_vcs_metadata_aliases_and_git_fatal_errors() {
        let repo = ScratchRepo::new();
        repo.write_bytes("base.txt", b"init\n");
        repo.commit_all("init");
        let wt_label = repo.dir.path().to_string_lossy().into_owned();
        let changes = repo.changes();

        // 1. Direct new-file exclusive restore must refuse case/HFS+/NTFS aliases of .git and .jj.
        for bad_path in [
            ".GIT/hooks/pwn",
            ".Git./config",
            ".git /config",
            "git~1/config",
            ".g\u{200c}it/config",
            ".JJ/repo",
        ] {
            let patch = format!(
                "# Worktree: {wt_label}\n# Original-Mode: 0600\n\
                 diff --git a/{bad_path} b/{bad_path}\n\
                 new file mode 100644\n\
                 --- /dev/null\n\
                 +++ b/{bad_path}\n\
                 @@ -0,0 +1 @@\n\
                 +evil\n"
            );
            let name = "1700000000005-bad-cafebabe.patch";
            std::fs::write(repo.backups.path().join(name), patch).unwrap();
            let err = changes
                .restore_discard_backup_checked(repo.backups.path(), name, Some(&wt_label), None)
                .unwrap_err();
            assert!(
                matches!(err, RestoreDiscardError::InvalidBackup(_)),
                "expected InvalidBackup for protected path {bad_path:?}, got {err:?}"
            );
            assert!(
                !repo.dir.path().join(".git/hooks/pwn").exists(),
                "must never write into .git metadata for {bad_path:?}"
            );
        }

        // 2. Local exclusive restore must NOT treat fatal git exit (128, non-repo)
        //    as untracked: it must surface the VcsError without writing the file.
        let non_repo = tempfile::tempdir().unwrap();
        let non_repo_label = non_repo.path().to_string_lossy().into_owned();
        let non_repo_changes = GitChanges::new(&repo.tool, non_repo.path());
        let valid_patch = format!(
            "# Worktree: {non_repo_label}\n# Original-Mode: 0600\n\
             diff --git a/secret.env b/secret.env\n\
             new file mode 100644\n\
             --- /dev/null\n\
             +++ b/secret.env\n\
             @@ -0,0 +1 @@\n\
             +SECRET=1\n"
        );
        let fatal_name = "1700000000006-fatal-12345678.patch";
        std::fs::write(repo.backups.path().join(fatal_name), valid_patch).unwrap();
        let fatal_err = non_repo_changes
            .restore_discard_backup_checked(
                repo.backups.path(),
                fatal_name,
                Some(&non_repo_label),
                None,
            )
            .unwrap_err();
        assert!(
            matches!(fatal_err, RestoreDiscardError::Vcs(_)),
            "fatal git ls-files exit 128 must surface Vcs error, got {fatal_err:?}"
        );
        assert!(
            !non_repo.path().join("secret.env").exists(),
            "fatal ls-files error must not create the file"
        );

        // 3. External staging MUST verify/preserve GID when group permissions
        //    affect access (e.g. 0640), failing closed when the required GID
        //    cannot be reproduced, and binding `# Original-Gid:` into the digest.
        if unsafe { libc::geteuid() } != 0 {
            let unchownable_gid = if unsafe { libc::getegid() } == 0 { 1u32 } else { 0u32 };
            let gid_patch = format!(
                "# Worktree: {wt_label}\n# Original-Mode: 0640\n# Original-Gid: {unchownable_gid}\n\
                 diff --git a/group_only.env b/group_only.env\n\
                 new file mode 100644\n\
                 --- /dev/null\n\
                 +++ b/group_only.env\n\
                 @@ -0,0 +1 @@\n\
                 +GROUP=1\n"
            );
            let gid_name = "1700000000007-gidfail-abcdef01.patch";
            std::fs::write(repo.backups.path().join(gid_name), &gid_patch).unwrap();
            let listed = list_discard_backups(repo.backups.path(), Some(&wt_label)).unwrap();
            let entry = listed.iter().find(|b| b.id == gid_name).unwrap();
            // Tampering only `# Original-Gid:` must invalidate the preview digest.
            let gid_tampered = gid_patch
                .replace(&format!("Original-Gid: {unchownable_gid}"), "Original-Gid: 99999");
            std::fs::write(repo.backups.path().join(gid_name), gid_tampered).unwrap();
            let tamper_err = changes
                .restore_discard_backup_checked(
                    repo.backups.path(),
                    gid_name,
                    Some(&wt_label),
                    Some(&entry.patch_sha256),
                )
                .unwrap_err();
            assert!(matches!(tamper_err, RestoreDiscardError::BackupChanged));

            // Unmodified un-chownable GID for 0640 must fail closed without creating the file.
            std::fs::write(repo.backups.path().join(gid_name), &gid_patch).unwrap();
            let gid_err = changes
                .restore_discard_backup_checked(
                    repo.backups.path(),
                    gid_name,
                    Some(&wt_label),
                    Some(&entry.patch_sha256),
                )
                .unwrap_err();
            assert!(
                matches!(gid_err, RestoreDiscardError::Vcs(_)),
                "mismatched un-chownable GID for 0640 must fail closed, got {gid_err:?}"
            );
            assert!(
                !repo.dir.path().join("group_only.env").exists(),
                "failed group verification must not publish the file"
            );

            // Modes where group is MORE restricted than other (`0604`, `0646`)
            // also have `group != other` and MUST preserve/verify original GID
            // (and capture `# Original-Gid:` at discard), failing closed when
            // the original GID cannot be reproduced or is missing in a legacy backup!
            for (label, mode_octal, fname, with_gid) in [
                ("0604 mismatched gid", "0604", "deny_group.env", Some(unchownable_gid)),
                ("0646 mismatched gid", "0646", "deny_group_write.env", Some(unchownable_gid)),
                ("legacy 0604 missing gid", "0604", "legacy_0604.env", None),
                ("legacy 0640 missing gid", "0640", "legacy_0640.env", None),
            ] {
                let gid_hdr =
                    with_gid.map(|g| format!("# Original-Gid: {g}\n")).unwrap_or_default();
                let patch = format!(
                    "# Worktree: {wt_label}\n# Original-Mode: {mode_octal}\n{gid_hdr}\
                     diff --git a/{fname} b/{fname}\n\
                     new file mode 100644\n\
                     --- /dev/null\n\
                     +++ b/{fname}\n\
                     @@ -0,0 +1 @@\n\
                     +SENSITIVE=1\n"
                );
                let name = format!("1700000000010-{mode_octal}-abcdef03.patch");
                std::fs::write(repo.backups.path().join(&name), &patch).unwrap();
                let err = changes
                    .restore_discard_backup_checked(
                        repo.backups.path(),
                        &name,
                        Some(&wt_label),
                        None,
                    )
                    .unwrap_err();
                assert!(
                    matches!(err, RestoreDiscardError::Vcs(_)),
                    "{label} must fail closed, got {err:?}"
                );
                assert!(!repo.dir.path().join(fname).exists(), "{label} must not publish the file");
            }

            // Discarding an untracked `0604` file MUST capture `# Original-Gid:`!
            std::fs::write(repo.dir.path().join("deny_group_discard.env"), "DENY_GROUP=1\n")
                .unwrap();
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(
                    repo.dir.path().join("deny_group_discard.env"),
                    std::fs::Permissions::from_mode(0o604),
                )
                .unwrap();
            }
            let d0604_preview =
                changes.file_patch("deny_group_discard.env", None, false, true).unwrap();
            let d0604_res = changes
                .apply_hunk_action(&HunkActionRequest {
                    path: "deny_group_discard.env",
                    old_path: None,
                    staged: false,
                    untracked: true,
                    hunk_index: 0,
                    selected_lines: None,
                    action: HunkAction::Discard,
                    expected_fingerprint: &d0604_preview.fingerprint,
                    backup_dir: Some(repo.backups.path()),
                    worktree_label: &wt_label,
                })
                .unwrap();
            let d0604_backup = d0604_res.backup_path.expect("discard backup expected");
            let d0604_raw = std::fs::read_to_string(&d0604_backup).unwrap();
            assert!(
                d0604_raw.contains("# Original-Mode: 0604\n")
                    && d0604_raw.contains("# Original-Gid: "),
                "discarding a 0604 untracked file must record both Original-Mode and Original-Gid: {d0604_raw}"
            );

            // In contrast, mode 0600 has equal group and other bits (`g == o == 0`),
            // so a differing staging GID does NOT block restore.
            let priv_patch = format!(
                "# Worktree: {wt_label}\n# Original-Mode: 0600\n# Original-Gid: {unchownable_gid}\n\
                 diff --git a/owner_only.env b/owner_only.env\n\
                 new file mode 100644\n\
                 --- /dev/null\n\
                 +++ b/owner_only.env\n\
                 @@ -0,0 +1 @@\n\
                 +OWNER=1\n"
            );
            let priv_name = "1700000000008-owneronly-abcdef02.patch";
            std::fs::write(repo.backups.path().join(priv_name), &priv_patch).unwrap();
            changes
                .restore_discard_backup_checked(
                    repo.backups.path(),
                    priv_name,
                    Some(&wt_label),
                    None,
                )
                .unwrap();
            assert_eq!(repo.read_bytes("owner_only.env"), b"OWNER=1\n");
        }
    }
}
