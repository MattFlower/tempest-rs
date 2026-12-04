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

use sha2::{Digest as _, Sha256};

use super::VcsError;
use crate::diff::{self, Row, RowKind};
use crate::pr::unified_diff::{parse_diff_git_header, unquote_git_path};

/// Maximum number of discard backup patches kept in `discard-backups/`.
const MAX_DISCARD_BACKUPS: usize = 50;

/// Maximum age of discard backup patches before pruning (7 days).
const MAX_DISCARD_BACKUP_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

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
    /// Any other Git, validation, or I/O failure.
    #[error("{0}")]
    Vcs(#[from] VcsError),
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
    pub is_deleted_file: bool,
    pub is_renamed: bool,
    pub is_binary: bool,
    pub file_mode: Option<String>,
    pub old_mode: Option<String>,
    pub new_mode: Option<String>,
    pub hunks: Vec<PatchHunk>,
    /// SHA-256 hex digest of the raw `git diff` section for this file.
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
    /// True when staging an untracked file needs `git add -N` first before
    /// piping `bytes` to `git apply --cached`.
    pub needs_intent_to_add: bool,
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
                b if b < 0x20 || b == 0x7f => {
                    use std::fmt::Write as _;
                    let _ = write!(&mut out, "\\{b:03o}");
                }
                _ => out.push(byte as char),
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

/// Parse git's diff output for `target_path` into a structured [`ParsedFilePatch`].
///
/// Preserves exact `\r` bytes in content lines (for CRLF files) and exact
/// `\ No newline at end of file` markers so built patches apply cleanly.
pub fn parse_file_patch(raw_diff: &str, target_path: &str) -> ParsedFilePatch {
    let sections = split_diff_sections(raw_diff);
    let matched = sections
        .iter()
        .copied()
        .find(|section| {
            let (old, new, deleted) = section_paths(section);
            if deleted {
                old.as_deref() == Some(target_path) || new.as_deref() == Some(target_path)
            } else {
                new.as_deref() == Some(target_path)
            }
        })
        .or_else(|| (sections.len() == 1).then(|| sections[0]));

    let Some(section) = matched else {
        return ParsedFilePatch {
            path: target_path.to_owned(),
            old_path: None,
            is_new_file: false,
            is_deleted_file: false,
            is_renamed: false,
            is_binary: false,
            file_mode: None,
            old_mode: None,
            new_mode: None,
            hunks: Vec::new(),
            fingerprint: sha256_hex(raw_diff.as_bytes()),
        };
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
        } else if let Some(rest) = raw_line.strip_prefix('+') {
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

    ParsedFilePatch {
        path,
        old_path,
        is_new_file,
        is_deleted_file,
        is_renamed,
        is_binary,
        file_mode,
        old_mode,
        new_mode,
        hunks,
        fingerprint,
    }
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
    if patch.is_binary || patch.hunks.is_empty() {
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
                needs_intent_to_add: false,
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
                needs_intent_to_add: false,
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
                needs_intent_to_add: false,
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

            // Build the raw line sequence for the target direction, grouping
            // contiguous `Removed* Added*` blocks so partial single-line
            // replacements land in place rather than after trailing unselected
            // lines.
            let mut emitted: Vec<EmittedLine<'_>> = Vec::with_capacity(lines.len() + 2);
            let mut cursor = 0usize;
            while cursor < lines.len() {
                if lines[cursor].kind == PatchLineKind::Context {
                    emitted.push(EmittedLine {
                        prefix: ' ',
                        raw_text: &lines[cursor].raw_text,
                        has_newline: lines[cursor].has_newline,
                    });
                    cursor += 1;
                    continue;
                }
                let rem_start = cursor;
                while cursor < lines.len() && lines[cursor].kind == PatchLineKind::Removed {
                    cursor += 1;
                }
                let rem_end = cursor;
                let add_start = cursor;
                while cursor < lines.len() && lines[cursor].kind == PatchLineKind::Added {
                    cursor += 1;
                }
                let add_end = cursor;

                if !is_reverse {
                    // Forward (Stage): applied to the old side (index).
                    // Keep every Removed line in its exact order (selected as '-',
                    // unselected as ' '), placing selected '+' lines immediately
                    // after the last selected '-' so in-place replacements keep
                    // their position ahead of trailing unselected '-' lines.
                    let last_sel_rem = (rem_start..rem_end).rfind(|i| selected_set.contains(i));
                    let split = last_sel_rem.map_or(rem_end, |i| i + 1);
                    for (idx, line) in lines.iter().enumerate().take(split).skip(rem_start) {
                        emitted.push(EmittedLine {
                            prefix: if selected_set.contains(&idx) { '-' } else { ' ' },
                            raw_text: &line.raw_text,
                            has_newline: line.has_newline,
                        });
                    }
                    for (idx, line) in lines.iter().enumerate().take(add_end).skip(add_start) {
                        if selected_set.contains(&idx) {
                            emitted.push(EmittedLine {
                                prefix: '+',
                                raw_text: &line.raw_text,
                                has_newline: line.has_newline,
                            });
                        }
                    }
                    for line in lines.iter().take(rem_end).skip(split) {
                        emitted.push(EmittedLine {
                            prefix: ' ',
                            raw_text: &line.raw_text,
                            has_newline: line.has_newline,
                        });
                    }
                } else {
                    // Reverse (Unstage / Discard): applied with `--reverse` to the
                    // new side (index or working tree). Keep every Added line in
                    // its exact order (selected as '+', unselected as ' '), placing
                    // selected '-' lines immediately before the first selected '+'
                    // so leading unselected '+' lines stay ahead of them.
                    let first_sel_add = (add_start..add_end).find(|i| selected_set.contains(i));
                    let split = first_sel_add.unwrap_or(add_start);
                    for line in lines.iter().take(split).skip(add_start) {
                        emitted.push(EmittedLine {
                            prefix: ' ',
                            raw_text: &line.raw_text,
                            has_newline: line.has_newline,
                        });
                    }
                    for (idx, line) in lines.iter().enumerate().take(rem_end).skip(rem_start) {
                        if selected_set.contains(&idx) {
                            emitted.push(EmittedLine {
                                prefix: '-',
                                raw_text: &line.raw_text,
                                has_newline: line.has_newline,
                            });
                        }
                    }
                    for (idx, line) in lines.iter().enumerate().take(add_end).skip(split) {
                        emitted.push(EmittedLine {
                            prefix: if selected_set.contains(&idx) { '+' } else { ' ' },
                            raw_text: &line.raw_text,
                            has_newline: line.has_newline,
                        });
                    }
                }
            }
            emitted = fixup_eof_context_lines(emitted, is_reverse);

            let out_old_count = emitted.iter().filter(|l| matches!(l.prefix, ' ' | '-')).count();
            let out_new_count = emitted.iter().filter(|l| matches!(l.prefix, ' ' | '+')).count();

            // Decide header shape based on file lifecycle and whether the file
            // is being created/deleted wholesale or modified partially.
            let mode = patch.file_mode.as_deref().unwrap_or("100644");
            let mut out = String::new();
            let mut needs_intent_to_add = false;

            let (out_old_start, out_new_start) = if patch.is_new_file {
                if !is_reverse {
                    // Staging an untracked or intent-to-add file: after
                    // `git add -N`, the file already exists as an empty blob
                    // in the index, so we patch it as `a/path -> b/path`.
                    needs_intent_to_add = true;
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
                needs_intent_to_add,
            })
        }
    }
}

fn fixup_eof_context_lines<'a>(
    emitted: Vec<EmittedLine<'a>>,
    is_reverse: bool,
) -> Vec<EmittedLine<'a>> {
    let mut fixed = Vec::with_capacity(emitted.len() + 1);
    for (idx, line) in emitted.iter().enumerate() {
        if line.prefix == ' ' && !line.has_newline {
            let followed_on_other_side = emitted[idx + 1..].iter().any(|next| {
                if !is_reverse {
                    matches!(next.prefix, ' ' | '+')
                } else {
                    matches!(next.prefix, ' ' | '-')
                }
            });
            if followed_on_other_side {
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

/// Save a recoverable discard backup patch under `backup_dir` (e.g.
/// `Paths::discard_backups_dir()`) with `0700`/`0600` permissions before
/// running `git apply --reverse`.
///
/// The saved file can be re-applied directly with `git apply "<path>"` to put
/// the discarded changes back.
pub fn save_discard_backup(
    backup_dir: &Path,
    worktree_label: &str,
    file_path: &str,
    patch_bytes: &[u8],
) -> Result<PathBuf, VcsError> {
    std::fs::create_dir_all(backup_dir).map_err(|error| {
        VcsError::new(format!(
            "Could not create discard backup directory {}: {error}",
            backup_dir.display()
        ))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(backup_dir, std::fs::Permissions::from_mode(0o700));
    }

    let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
    let slug = sanitize_backup_slug(file_path);
    let short_id = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let filename = format!("{now_ms}-{slug}-{short_id}.patch");
    let backup_path = backup_dir.join(filename);

    let mut open = std::fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open.mode(0o600);
    }
    let mut file = open.open(&backup_path).map_err(|error| {
        VcsError::new(format!("Could not save discard backup {}: {error}", backup_path.display()))
    })?;

    let header = format!(
        "# Saved by Tempest before discarding changes\n\
         # Worktree: {}\n\
         # File: {}\n\
         # Restore with: git apply \"{}\"\n\n",
        sanitize_comment_line(worktree_label),
        sanitize_comment_line(file_path),
        sanitize_comment_line(&backup_path.to_string_lossy()),
    );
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

    prune_discard_backups(backup_dir, &backup_path);
    Ok(backup_path)
}

fn prune_discard_backups(backup_dir: &Path, keep: &Path) {
    let Ok(entries) = std::fs::read_dir(backup_dir) else {
        return;
    };
    let now = SystemTime::now();
    let mut patches: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep || path.extension().and_then(|e| e.to_str()) != Some("patch") {
            continue;
        }
        let modified =
            entry.metadata().and_then(|meta| meta.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
        if now.duration_since(modified).is_ok_and(|age| age > MAX_DISCARD_BACKUP_AGE) {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        patches.push((modified, path));
    }
    // Keep at most `MAX_DISCARD_BACKUPS - 1` older backups alongside `keep`.
    let limit = MAX_DISCARD_BACKUPS.saturating_sub(1);
    if patches.len() > limit {
        patches.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (_, old) in patches.into_iter().skip(limit) {
            let _ = std::fs::remove_file(old);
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

        // Stage ONLY -rem1 and +add2: +add2 replaces -rem1 in place before
        // unselected -rem2 (which stays in the index as context), while +add1
        // is dropped.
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
        assert_eq!(repo.read_index_bytes("f.txt"), b"ctx1\nadd2\nrem2\nctx2\n");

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
    fn discard_backup_pruning_caps_count() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..55 {
            save_discard_backup(dir.path(), "/ws", "a.txt", format!("patch {i}\n").as_bytes())
                .unwrap();
        }
        let count = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("patch"))
            .count();
        assert!(count <= MAX_DISCARD_BACKUPS, "count={count}");
    }
}
