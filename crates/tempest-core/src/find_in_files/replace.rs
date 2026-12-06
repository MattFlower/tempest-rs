//! Safe, atomic replace-across-files engine and undo backup store.
//!
//! All I/O runs synchronously here and is called from a background executor.
//! Replacements are always computed from the file as it stands at the moment of
//! writing; stale files, binary/unsupported encodings, and escaping symlinks
//! are skipped and reported rather than half-rewritten.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::PathResolver;

use super::{MAX_RESULTS, Query, SearchResult, search_with_cancel};

/// Maximum file size eligible for replace (matches the built-in editor cap).
pub const MAX_REPLACE_FILE_BYTES: u64 = 20 * 1024 * 1024;
/// Maximum lines collected per file during search (matches `rg --max-count 50`).
pub const MAX_LINES_PER_FILE: usize = 50;
/// Retention period for on-disk replace undo backups (7 days).
pub const REPLACE_BACKUP_MAX_AGE_SECS: u64 = 7 * 24 * 60 * 60;
/// Maximum number of replace undo batches retained on disk.
pub const REPLACE_BACKUP_MAX_COUNT: usize = 20;

/// Human-readable description of how long replace undo backups are kept.
pub fn replace_backup_retention_rule() -> String {
    format!(
        "Undo available for {} days (up to {} recent replaces).",
        REPLACE_BACKUP_MAX_AGE_SECS / 86_400,
        REPLACE_BACKUP_MAX_COUNT,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TextEncoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkipReason {
    FileChangedSinceSearch,
    MatchNoLongerPresent,
    BinaryFile,
    UnsupportedEncoding,
    SymlinkOutsideWorktree,
    DanglingSymlink,
    OutsideWorktree,
    ProtectedVcsPath,
    NotARegularFile,
    TooLarge,
    ReadOnly,
    OpenEditorUnsaved,
    EditorBecameDirty,
    ChangedSinceReplace,
    BackupMissingOrCorrupt,
    IoError(String),
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FileChangedSinceSearch => write!(f, "changed on disk since search"),
            Self::MatchNoLongerPresent => write!(f, "match no longer present at expected position"),
            Self::BinaryFile => write!(f, "binary file"),
            Self::UnsupportedEncoding => {
                write!(f, "unsupported text encoding (not valid UTF-8/UTF-16)")
            }
            Self::SymlinkOutsideWorktree => write!(f, "symlink points outside worktree"),
            Self::DanglingSymlink => write!(f, "dangling symlink"),
            Self::OutsideWorktree => write!(f, "path is outside worktree"),
            Self::ProtectedVcsPath => write!(f, "inside .git or .jj metadata"),
            Self::NotARegularFile => write!(f, "not a regular file"),
            Self::TooLarge => write!(f, "file exceeds 20 MB limit"),
            Self::ReadOnly => write!(f, "file is read-only"),
            Self::OpenEditorUnsaved => write!(f, "open in editor with unsaved changes"),
            Self::EditorBecameDirty => write!(f, "edited in an open editor during replace"),
            Self::ChangedSinceReplace => write!(f, "file changed since replace — not overwritten"),
            Self::BackupMissingOrCorrupt => write!(f, "backup snapshot missing or corrupted"),
            Self::IoError(msg) => write!(f, "{msg}"),
        }
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Decode raw file bytes in a supported text encoding, rejecting binary files
/// and unsupported encodings.
pub fn decode_text(bytes: &[u8]) -> Result<(String, TextEncoding), SkipReason> {
    if bytes.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) || bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF])
    {
        return Err(SkipReason::UnsupportedEncoding);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        if rest.contains(&0) {
            return Err(SkipReason::BinaryFile);
        }
        let text = std::str::from_utf8(rest).map_err(|_| SkipReason::UnsupportedEncoding)?;
        return Ok((text.to_owned(), TextEncoding::Utf8Bom));
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16(rest, true).map(|text| (text, TextEncoding::Utf16Le));
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16(rest, false).map(|text| (text, TextEncoding::Utf16Be));
    }
    if bytes.contains(&0) {
        return Err(SkipReason::BinaryFile);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| SkipReason::UnsupportedEncoding)?;
    Ok((text.to_owned(), TextEncoding::Utf8))
}

fn decode_utf16(rest: &[u8], little_endian: bool) -> Result<String, SkipReason> {
    if !rest.len().is_multiple_of(2) {
        return Err(SkipReason::UnsupportedEncoding);
    }
    let units = rest.as_chunks::<2>().0.iter().map(|&pair| {
        if little_endian { u16::from_le_bytes(pair) } else { u16::from_be_bytes(pair) }
    });
    let mut text = String::with_capacity(rest.len() / 2);
    for decoded in char::decode_utf16(units) {
        let ch = decoded.map_err(|_| SkipReason::UnsupportedEncoding)?;
        if ch == '\0' {
            return Err(SkipReason::BinaryFile);
        }
        text.push(ch);
    }
    Ok(text)
}

/// Re-encode text back to bytes preserving the original encoding and BOM.
pub fn encode_text(text: &str, encoding: TextEncoding) -> Vec<u8> {
    match encoding {
        TextEncoding::Utf8 => text.as_bytes().to_vec(),
        TextEncoding::Utf8Bom => {
            let mut out = Vec::with_capacity(3 + text.len());
            out.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
            out.extend_from_slice(text.as_bytes());
            out
        }
        TextEncoding::Utf16Le | TextEncoding::Utf16Be => {
            let le = encoding == TextEncoding::Utf16Le;
            let mut out = Vec::with_capacity(2 + text.len() * 2);
            out.extend_from_slice(if le { &[0xFF, 0xFE] } else { &[0xFE, 0xFF] });
            for unit in text.encode_utf16() {
                out.extend_from_slice(&if le { unit.to_le_bytes() } else { unit.to_be_bytes() });
            }
            out
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplitLine<'a> {
    pub text: &'a str,
    pub ending: &'a str,
}

/// Split `text` into lines while preserving each line's exact ending (`"\r\n"`,
/// `"\n"`, or `""`). Concatenating `(line.text + line.ending)` reproduces `text`.
pub fn split_lines_preserving_endings(text: &str) -> Vec<SplitLine<'_>> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            let (end, ending) = if idx > start && bytes[idx - 1] == b'\r' {
                (idx - 1, "\r\n")
            } else {
                (idx, "\n")
            };
            lines.push(SplitLine { text: &text[start..end], ending });
            start = idx + 1;
        }
    }
    if start < text.len() {
        lines.push(SplitLine { text: &text[start..], ending: "" });
    }
    lines
}

#[derive(Clone, Debug)]
pub struct CompiledQuery {
    regex: Regex,
    is_regex: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinePreview {
    pub before: String,
    pub after: String,
    pub before_range: (usize, usize),
    pub after_range: (usize, usize),
}

impl CompiledQuery {
    pub fn compile(query: &Query) -> Result<Self, String> {
        if query.text.is_empty() {
            return Err("Search query is empty".to_owned());
        }
        let pattern = if query.is_regex { query.text.clone() } else { regex::escape(&query.text) };
        let regex = RegexBuilder::new(&pattern)
            .case_insensitive(!query.case_sensitive)
            .multi_line(false)
            .build()
            .map_err(|err| format!("Invalid regex: {err}"))?;
        Ok(Self { regex, is_regex: query.is_regex })
    }

    pub fn find_line_matches(&self, line: &str) -> Vec<(usize, usize)> {
        self.regex.find_iter(line).map(|m| (m.start(), m.end())).collect()
    }

    fn expand_caps(&self, caps: &regex::Captures<'_>, replacement: &str, out: &mut String) {
        if self.is_regex {
            caps.expand(replacement, out);
        } else {
            out.push_str(replacement);
        }
    }

    pub fn preview_line(
        &self,
        line: &str,
        selected_indices: &[usize],
        focus_index: usize,
        replacement: &str,
    ) -> Option<LinePreview> {
        let mut after = String::with_capacity(line.len());
        let mut cursor = 0usize;
        let (mut before_range, mut after_range) = (None, None);
        for (idx, caps) in self.regex.captures_iter(line).enumerate() {
            let m = caps.get(0)?;
            after.push_str(&line[cursor..m.start()]);
            let out_start = after.len();
            if selected_indices.contains(&idx) {
                self.expand_caps(&caps, replacement, &mut after);
            } else {
                after.push_str(m.as_str());
            }
            if idx == focus_index {
                before_range = Some((m.start(), m.end()));
                after_range = Some((out_start, after.len()));
            }
            cursor = m.end();
        }
        after.push_str(&line[cursor..]);
        Some(LinePreview {
            before: line.to_owned(),
            after,
            before_range: before_range?,
            after_range: after_range?,
        })
    }

    pub fn replace_line_selected(
        &self,
        line: &str,
        expected: &[(usize, (usize, usize))],
        replacement: &str,
    ) -> Result<(String, usize), SkipReason> {
        if expected.is_empty() {
            return Ok((line.to_owned(), 0));
        }
        let mut target_map: BTreeMap<usize, (usize, usize)> = BTreeMap::new();
        for &(idx, range) in expected {
            if let Some(&prev) = target_map.get(&idx)
                && prev != range
            {
                return Err(SkipReason::MatchNoLongerPresent);
            }
            target_map.insert(idx, range);
        }
        let captures: Vec<regex::Captures<'_>> = self.regex.captures_iter(line).collect();
        for (&idx, &expected_range) in &target_map {
            let Some(m) = captures.get(idx).and_then(|c| c.get(0)) else {
                return Err(SkipReason::MatchNoLongerPresent);
            };
            if (m.start(), m.end()) != expected_range {
                return Err(SkipReason::MatchNoLongerPresent);
            }
        }
        let mut out = String::with_capacity(line.len());
        let (mut cursor, mut replaced) = (0usize, 0usize);
        for (idx, caps) in captures.iter().enumerate() {
            let Some(m) = caps.get(0) else { continue };
            out.push_str(&line[cursor..m.start()]);
            if target_map.contains_key(&idx) {
                self.expand_caps(caps, replacement, &mut out);
                replaced += 1;
            } else {
                out.push_str(m.as_str());
            }
            cursor = m.end();
        }
        out.push_str(&line[cursor..]);
        Ok((out, replaced))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchLine {
    pub line_number: u32,
    pub line_text: String,
    pub submatches: Vec<(usize, usize)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileSearchGroup {
    pub file_path: String,
    pub canonical_path: Option<PathBuf>,
    pub relative_path: String,
    pub sha256: Option<String>,
    pub encoding: Option<TextEncoding>,
    pub is_unsaved_buffer: bool,
    pub skip_reason: Option<SkipReason>,
    pub lines: Vec<SearchLine>,
    pub hit_file_limit: bool,
}

impl FileSearchGroup {
    fn skipped(
        file_path: String,
        canonical_path: Option<PathBuf>,
        relative_path: String,
        sha256: Option<String>,
        reason: SkipReason,
    ) -> Self {
        Self {
            file_path,
            canonical_path,
            relative_path,
            sha256,
            encoding: None,
            is_unsaved_buffer: false,
            skip_reason: Some(reason),
            lines: Vec::new(),
            hit_file_limit: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchWithSnapshots {
    pub result: SearchResult,
    pub files: Vec<FileSearchGroup>,
}

/// Search a worktree with ripgrep and snapshot matched files (plus any open
/// unsaved editor buffers in that worktree) so previews and replacements share
/// exact match offsets and SHA-256 digests.
pub fn search_with_snapshots(
    worktree: &Path,
    query: &Query,
    resolver: &PathResolver,
    dirty_buffers: &HashMap<PathBuf, String>,
    cancel: &AtomicBool,
) -> SearchWithSnapshots {
    if query.text.trim().is_empty() {
        return SearchWithSnapshots::default();
    }
    let compiled = match CompiledQuery::compile(query) {
        Ok(c) => c,
        Err(err) => {
            return SearchWithSnapshots {
                result: SearchResult { error: Some(err), ..Default::default() },
                files: Vec::new(),
            };
        }
    };
    let Some(canon_worktree) = fs::canonicalize(worktree).ok().filter(|p| p.is_dir()) else {
        return SearchWithSnapshots {
            result: SearchResult {
                error: Some("Worktree path not found".to_owned()),
                ..Default::default()
            },
            files: Vec::new(),
        };
    };

    let raw = search_with_cancel(worktree, query, resolver, cancel);
    if cancel.load(Ordering::Relaxed) {
        return SearchWithSnapshots::default();
    }
    if raw.error.is_some() {
        return SearchWithSnapshots { result: raw, files: Vec::new() };
    }

    let mut by_file: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    for m in &raw.matches {
        by_file.entry(m.file_path.clone()).or_default().push(m.line_number);
    }

    let (mut groups, mut seen_canon) = (Vec::new(), HashSet::new());
    let (mut total_lines, mut truncated) = (0usize, raw.truncated);

    // 1. Scan open unsaved buffers directly so previews/replaces match live edits.
    let mut dirty_sorted: Vec<(&PathBuf, &String)> = dirty_buffers.iter().collect();
    dirty_sorted.sort_by_key(|(a, _)| *a);
    for (dirty_path, buffer_text) in dirty_sorted {
        if cancel.load(Ordering::Relaxed) {
            return SearchWithSnapshots::default();
        }
        let canon = fs::canonicalize(dirty_path).unwrap_or_else(|_| dirty_path.clone());
        let Ok(rel_owned) = canon.strip_prefix(&canon_worktree).map(Path::to_path_buf) else {
            continue;
        };
        if is_protected_vcs_relative(&rel_owned) {
            continue;
        }
        seen_canon.insert(canon.clone());
        let (mut lines, mut hit_file_limit) = (Vec::new(), false);
        for (idx, split) in split_lines_preserving_endings(buffer_text).into_iter().enumerate() {
            let subs = compiled.find_line_matches(split.text);
            if subs.is_empty() {
                continue;
            }
            if lines.len() >= MAX_LINES_PER_FILE {
                hit_file_limit = true;
                truncated = true;
                break;
            }
            if total_lines >= MAX_RESULTS {
                truncated = true;
                break;
            }
            total_lines += 1;
            lines.push(SearchLine {
                line_number: (idx + 1) as u32,
                line_text: split.text.to_owned(),
                submatches: subs,
            });
        }
        if !lines.is_empty() {
            groups.push(FileSearchGroup {
                file_path: dirty_path.to_string_lossy().into_owned(),
                canonical_path: Some(canon),
                relative_path: rel_owned.to_string_lossy().into_owned(),
                sha256: Some(sha256_hex(buffer_text.as_bytes())),
                encoding: Some(TextEncoding::Utf8),
                is_unsaved_buffer: true,
                skip_reason: None,
                lines,
                hit_file_limit,
            });
        }
    }

    // 2. Snapshot each disk file matched by ripgrep.
    for (file_path, rg_line_numbers) in by_file {
        if cancel.load(Ordering::Relaxed) {
            return SearchWithSnapshots::default();
        }
        let path = PathBuf::from(&file_path);
        let rel_fallback = relative_display(&path, worktree, &canon_worktree);
        let (canon, rel_path) = match resolve_contained_path(&canon_worktree, &path) {
            Ok(resolved) => resolved,
            Err(reason) => {
                groups.push(FileSearchGroup::skipped(file_path, None, rel_fallback, None, reason));
                continue;
            }
        };
        if !seen_canon.insert(canon.clone()) {
            continue;
        }
        let rel_str = rel_path.to_string_lossy().into_owned();
        let (bytes, _) = match read_contained_file(&canon_worktree, &rel_path) {
            Ok(data) => data,
            Err(reason) => {
                groups.push(FileSearchGroup::skipped(
                    file_path,
                    Some(canon),
                    rel_str,
                    None,
                    reason,
                ));
                continue;
            }
        };
        let digest = sha256_hex(&bytes);
        let (decoded, encoding) = match decode_text(&bytes) {
            Ok(pair) => pair,
            Err(reason) => {
                groups.push(FileSearchGroup::skipped(
                    file_path,
                    Some(canon),
                    rel_str,
                    Some(digest),
                    reason,
                ));
                continue;
            }
        };

        let all_lines = split_lines_preserving_endings(&decoded);
        let hit_file_limit = rg_line_numbers.len() >= MAX_LINES_PER_FILE;
        let (mut lines, mut seen_lines) = (Vec::new(), HashSet::new());
        for line_number in rg_line_numbers {
            if !seen_lines.insert(line_number) {
                continue;
            }
            let Some(split) = line_number.checked_sub(1).and_then(|i| all_lines.get(i as usize))
            else {
                continue;
            };
            let subs = compiled.find_line_matches(split.text);
            if subs.is_empty() {
                continue;
            }
            if total_lines >= MAX_RESULTS {
                truncated = true;
                break;
            }
            total_lines += 1;
            lines.push(SearchLine {
                line_number,
                line_text: split.text.to_owned(),
                submatches: subs,
            });
        }
        if !lines.is_empty() {
            groups.push(FileSearchGroup {
                file_path,
                canonical_path: Some(canon),
                relative_path: rel_str,
                sha256: Some(digest),
                encoding: Some(encoding),
                is_unsaved_buffer: false,
                skip_reason: None,
                lines,
                hit_file_limit,
            });
        }
    }

    groups.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    SearchWithSnapshots {
        result: SearchResult { matches: Vec::new(), truncated, error: None },
        files: groups,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineReplaceTarget {
    pub line_number: u32,
    pub expected_line_text: Option<String>,
    pub submatches: Vec<(usize, (usize, usize))>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileReplaceTarget {
    pub file_path: PathBuf,
    pub expected_sha256: Option<String>,
    pub lines: Vec<LineReplaceTarget>,
}

pub type EditorDirtyWatch = (Arc<AtomicBool>, Arc<AtomicU64>, u64);

pub struct ReplaceOptions<'a> {
    pub worktree: &'a Path,
    pub query: &'a Query,
    pub replacement: &'a str,
    pub backup_dir: Option<&'a Path>,
    pub cancel: Option<&'a AtomicBool>,
    pub dirty_watches: &'a HashMap<PathBuf, EditorDirtyWatch>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplaceProgress {
    pub done_files: usize,
    pub total_files: usize,
    pub current_file: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplacedFile {
    pub file_path: PathBuf,
    pub canonical_path: PathBuf,
    pub relative_path: String,
    pub matches_replaced: usize,
    pub before_sha256: String,
    pub after_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkippedFile {
    pub file_path: PathBuf,
    pub relative_path: String,
    pub reason: SkipReason,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplaceSummary {
    pub replaced_files: Vec<ReplacedFile>,
    pub skipped_files: Vec<SkippedFile>,
    pub total_matches_replaced: usize,
    pub cancelled: bool,
    pub backup_id: Option<String>,
    pub error: Option<String>,
}

/// Apply replacements to an in-memory string (used for open dirty editors).
pub fn apply_replace_in_memory(
    text: &str,
    query: &Query,
    replacement: &str,
    targets: &[LineReplaceTarget],
    expected_sha256: Option<&str>,
) -> Result<(String, usize), SkipReason> {
    if let Some(expected) = expected_sha256
        && sha256_hex(text.as_bytes()) != expected
    {
        return Err(SkipReason::FileChangedSinceSearch);
    }
    let compiled = CompiledQuery::compile(query).map_err(SkipReason::IoError)?;
    replace_decoded_text(text, &compiled, replacement, targets)
}

fn replace_decoded_text(
    text: &str,
    compiled: &CompiledQuery,
    replacement: &str,
    targets: &[LineReplaceTarget],
) -> Result<(String, usize), SkipReason> {
    type LineTargetGroup<'a> = (Option<&'a str>, Vec<(usize, (usize, usize))>);
    let lines = split_lines_preserving_endings(text);
    let mut by_line: BTreeMap<u32, LineTargetGroup<'_>> = BTreeMap::new();
    for target in targets {
        if target.submatches.is_empty() {
            continue;
        }
        let entry = by_line
            .entry(target.line_number)
            .or_insert_with(|| (target.expected_line_text.as_deref(), Vec::new()));
        if entry.0.is_none() {
            entry.0 = target.expected_line_text.as_deref();
        }
        entry.1.extend_from_slice(&target.submatches);
    }
    if by_line.is_empty() {
        return Ok((text.to_owned(), 0));
    }
    for (&line_num, (expected_text, _)) in &by_line {
        let Some(split) = line_num.checked_sub(1).and_then(|i| lines.get(i as usize)) else {
            return Err(SkipReason::MatchNoLongerPresent);
        };
        if let Some(expected) = expected_text
            && split.text != *expected
        {
            return Err(SkipReason::FileChangedSinceSearch);
        }
    }
    let (mut out, mut total) = (String::with_capacity(text.len()), 0usize);
    for (idx, split) in lines.iter().enumerate() {
        if let Some((_, submatches)) = by_line.get(&((idx + 1) as u32)) {
            let (replaced_line, count) =
                compiled.replace_line_selected(split.text, submatches, replacement)?;
            out.push_str(&replaced_line);
            total += count;
        } else {
            out.push_str(split.text);
        }
        out.push_str(split.ending);
    }
    Ok((out, total))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaceBackupManifest {
    pub id: String,
    pub worktree: String,
    pub created_at_ms: u64,
    pub query_text: String,
    pub replacement: String,
    pub is_regex: bool,
    pub case_sensitive: bool,
    pub total_matches: usize,
    pub restored_at_ms: Option<u64>,
    pub files: Vec<ReplaceBackupFile>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaceBackupFile {
    pub relative_path: String,
    pub backup_blob: String,
    pub original_sha256: String,
    pub after_sha256: String,
    pub mode: u32,
    pub matches_replaced: usize,
}

fn watch_triggered(watches: &HashMap<PathBuf, EditorDirtyWatch>, canon: &Path) -> bool {
    watches.get(canon).is_some_and(|(dirty, epoch, base)| {
        dirty.load(Ordering::Acquire) || epoch.load(Ordering::Acquire) != *base
    })
}

fn relative_display(path: &Path, worktree: &Path, canon_worktree: &Path) -> String {
    path.strip_prefix(worktree)
        .or_else(|_| path.strip_prefix(canon_worktree))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string_lossy().into_owned())
}

#[allow(clippy::too_many_arguments)]
fn replace_one_disk_file(
    target: &FileReplaceTarget,
    canon: PathBuf,
    rel_path: &Path,
    rel_str: &str,
    canon_worktree: &Path,
    compiled: &CompiledQuery,
    replacement: &str,
    watches: &HashMap<PathBuf, EditorDirtyWatch>,
    backup_root: Option<&Path>,
    batch_id: &str,
    batch_dir: &mut Option<PathBuf>,
    backup_files: &mut Vec<ReplaceBackupFile>,
) -> Result<Option<ReplacedFile>, SkipReason> {
    if watch_triggered(watches, &canon) {
        return Err(SkipReason::EditorBecameDirty);
    }
    let (orig_bytes, stat) = read_contained_file(canon_worktree, rel_path)?;
    let before_sha256 = sha256_hex(&orig_bytes);
    if target.expected_sha256.as_ref().is_some_and(|e| e != &before_sha256) {
        return Err(SkipReason::FileChangedSinceSearch);
    }
    let (decoded, encoding) = decode_text(&orig_bytes)?;
    let (new_text, replaced_count) =
        replace_decoded_text(&decoded, compiled, replacement, &target.lines)?;
    if replaced_count == 0 {
        return Ok(None);
    }
    let new_bytes = encode_text(&new_text, encoding);
    let after_sha256 = sha256_hex(&new_bytes);
    if watch_triggered(watches, &canon) {
        return Err(SkipReason::EditorBecameDirty);
    }

    let mut blob_name_for_file = None;
    if let Some(root) = backup_root {
        let dir = match batch_dir.as_ref() {
            Some(existing) => existing.clone(),
            None => {
                let created = ensure_batch_dir(root, batch_id)?;
                *batch_dir = Some(created.clone());
                created
            }
        };
        let blob_name = format!("{}.orig", backup_files.len());
        write_private_file(&dir, &blob_name, &orig_bytes)?;
        blob_name_for_file = Some(blob_name);
    }

    if let Err(reason) = write_contained_file_atomic(canon_worktree, rel_path, &new_bytes, &stat) {
        if let (Some(dir), Some(blob)) = (batch_dir.as_ref(), &blob_name_for_file) {
            let _ = fs::remove_file(dir.join(blob));
        }
        return Err(reason);
    }

    if let Some(blob_name) = blob_name_for_file {
        backup_files.push(ReplaceBackupFile {
            relative_path: rel_str.to_owned(),
            backup_blob: blob_name,
            original_sha256: before_sha256.clone(),
            after_sha256: after_sha256.clone(),
            mode: stat.mode,
            matches_replaced: replaced_count,
        });
    }
    Ok(Some(ReplacedFile {
        file_path: target.file_path.clone(),
        canonical_path: canon,
        relative_path: rel_str.to_owned(),
        matches_replaced: replaced_count,
        before_sha256,
        after_sha256,
    }))
}

/// Apply replacements across disk files safely, atomically, and with progress
/// and optional undo backup creation.
pub fn apply_replace_with_progress(
    targets: &[FileReplaceTarget],
    options: &ReplaceOptions<'_>,
    on_progress: &mut dyn FnMut(ReplaceProgress),
) -> ReplaceSummary {
    let mut summary = ReplaceSummary::default();
    let compiled = match CompiledQuery::compile(options.query) {
        Ok(c) => c,
        Err(err) => {
            summary.error = Some(err);
            return summary;
        }
    };
    let Some(canon_worktree) = fs::canonicalize(options.worktree).ok().filter(|p| p.is_dir())
    else {
        summary.error = Some("Worktree path not found".to_owned());
        return summary;
    };
    let mut canon_watches = HashMap::with_capacity(options.dirty_watches.len());
    for (p, watch) in options.dirty_watches {
        canon_watches.insert(p.clone(), watch.clone());
        if let Ok(c) = fs::canonicalize(p) {
            canon_watches.insert(c, watch.clone());
        }
    }

    let now_ms = now_unix_ms();
    let batch_id = format!("{now_ms}-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let (mut batch_dir, mut backup_files, mut seen_canon) = (None, Vec::new(), HashSet::new());

    let total_files = targets.len();
    for (idx, target) in targets.iter().enumerate() {
        if options.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            summary.cancelled = true;
            break;
        }
        let rel_fallback = relative_display(&target.file_path, options.worktree, &canon_worktree);
        on_progress(ReplaceProgress {
            done_files: idx,
            total_files,
            current_file: rel_fallback.clone(),
        });

        let (canon, rel_path) = match resolve_contained_path(&canon_worktree, &target.file_path) {
            Ok(pair) => pair,
            Err(reason) => {
                summary.skipped_files.push(SkippedFile {
                    file_path: target.file_path.clone(),
                    relative_path: rel_fallback,
                    reason,
                });
                continue;
            }
        };
        if !seen_canon.insert(canon.clone()) {
            continue;
        }
        let rel_str = rel_path.to_string_lossy().into_owned();
        match replace_one_disk_file(
            target,
            canon,
            &rel_path,
            &rel_str,
            &canon_worktree,
            &compiled,
            options.replacement,
            &canon_watches,
            options.backup_dir,
            &batch_id,
            &mut batch_dir,
            &mut backup_files,
        ) {
            Ok(Some(replaced)) => {
                summary.total_matches_replaced += replaced.matches_replaced;
                summary.replaced_files.push(replaced);
            }
            Ok(None) => {}
            Err(reason) => summary.skipped_files.push(SkippedFile {
                file_path: target.file_path.clone(),
                relative_path: rel_str,
                reason,
            }),
        }
    }

    on_progress(ReplaceProgress {
        done_files: total_files,
        total_files,
        current_file: String::new(),
    });

    if let (Some(backup_root), Some(dir)) = (options.backup_dir, &batch_dir) {
        if backup_files.is_empty() {
            let _ = fs::remove_dir_all(dir);
        } else {
            let manifest = ReplaceBackupManifest {
                id: batch_id.clone(),
                worktree: canon_worktree.to_string_lossy().into_owned(),
                created_at_ms: now_ms,
                query_text: options.query.text.clone(),
                replacement: options.replacement.to_owned(),
                is_regex: options.query.is_regex,
                case_sensitive: options.query.case_sensitive,
                total_matches: summary.total_matches_replaced,
                restored_at_ms: None,
                files: backup_files,
            };
            if let Ok(json) = serde_json::to_vec_pretty(&manifest)
                && write_private_file_atomic(dir, "manifest.json", &json).is_ok()
            {
                summary.backup_id = Some(batch_id.clone());
                prune_replace_backups(backup_root, Some(&batch_id));
            }
        }
    }
    summary
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UndoSummary {
    pub restored_files: Vec<PathBuf>,
    pub skipped_files: Vec<SkippedFile>,
    pub cancelled: bool,
    pub error: Option<String>,
}

/// List non-expired replace backup manifests for `worktree`, newest first.
pub fn list_replace_backups(backup_dir: &Path, worktree: &Path) -> Vec<ReplaceBackupManifest> {
    let Ok(canon_wt) = fs::canonicalize(worktree) else { return Vec::new() };
    let Ok(meta) = fs::symlink_metadata(backup_dir) else { return Vec::new() };
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(backup_dir) else { return Vec::new() };
    let (now_ms, max_age_ms) = (now_unix_ms(), REPLACE_BACKUP_MAX_AGE_SECS * 1000);
    let canon_wt_str = canon_wt.to_string_lossy();
    let mut manifests = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue };
        if !is_valid_batch_id(&name) {
            continue;
        }
        let Ok(bytes) = read_private_file(&entry.path(), "manifest.json") else { continue };
        let Ok(m) = serde_json::from_slice::<ReplaceBackupManifest>(&bytes) else { continue };
        if m.id == name
            && m.worktree == canon_wt_str.as_ref()
            && now_ms.saturating_sub(m.created_at_ms) <= max_age_ms
        {
            manifests.push(m);
        }
    }
    manifests.sort_by(|a, b| b.created_at_ms.cmp(&a.created_at_ms).then_with(|| b.id.cmp(&a.id)));
    manifests
}

fn undo_one_disk_file(
    file: &ReplaceBackupFile,
    canon_worktree: &Path,
    batch_dir: &Path,
    dirty_paths: &HashSet<PathBuf>,
) -> Result<PathBuf, SkipReason> {
    let rel_path = PathBuf::from(&file.relative_path);
    if !is_safe_relative_path(&rel_path) || is_protected_vcs_relative(&rel_path) {
        return Err(SkipReason::OutsideWorktree);
    }
    let full_path = canon_worktree.join(&rel_path);
    let (canon, verified_rel) = resolve_contained_path(canon_worktree, &full_path)?;
    if dirty_paths.contains(&canon) {
        return Err(SkipReason::OpenEditorUnsaved);
    }
    let (current_bytes, mut current_stat) = read_contained_file(canon_worktree, &verified_rel)?;
    if sha256_hex(&current_bytes) != file.after_sha256 {
        return Err(SkipReason::ChangedSinceReplace);
    }
    if !is_valid_blob_name(&file.backup_blob) {
        return Err(SkipReason::BackupMissingOrCorrupt);
    }
    let orig_bytes = read_private_file(batch_dir, &file.backup_blob)
        .map_err(|_| SkipReason::BackupMissingOrCorrupt)?;
    if sha256_hex(&orig_bytes) != file.original_sha256 {
        return Err(SkipReason::BackupMissingOrCorrupt);
    }
    current_stat.mode = file.mode;
    write_contained_file_atomic(canon_worktree, &verified_rel, &orig_bytes, &current_stat)?;
    Ok(canon)
}

/// Undo a previously recorded replace batch, refusing any file that changed on
/// disk since the replace or is currently open with unsaved edits.
pub fn undo_replace_batch(
    backup_dir: &Path,
    batch_id: &str,
    worktree: &Path,
    dirty_paths: &HashSet<PathBuf>,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(ReplaceProgress),
) -> UndoSummary {
    let mut summary = UndoSummary::default();
    let fail = |msg: String| UndoSummary { error: Some(msg), ..Default::default() };
    if !is_valid_batch_id(batch_id) {
        return fail("Invalid replace backup identifier".into());
    }
    let Some(canon_worktree) = fs::canonicalize(worktree).ok().filter(|p| p.is_dir()) else {
        return fail("Worktree path not found".into());
    };
    let batch_dir = backup_dir.join(batch_id);
    let valid_dir =
        |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
    if !valid_dir(backup_dir) || !valid_dir(&batch_dir) {
        return fail("Replace backup not found".into());
    }
    let manifest_bytes = match read_private_file(&batch_dir, "manifest.json") {
        Ok(b) => b,
        Err(reason) => return fail(format!("Could not read replace backup: {reason}")),
    };
    let Ok(mut manifest) = serde_json::from_slice::<ReplaceBackupManifest>(&manifest_bytes) else {
        return fail("Replace backup manifest is corrupted".into());
    };
    if manifest.id != batch_id || manifest.worktree != canon_worktree.to_string_lossy().as_ref() {
        return fail("Replace backup does not belong to this worktree".into());
    }

    let total_files = manifest.files.len();
    for (idx, file) in manifest.files.iter().enumerate() {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            summary.cancelled = true;
            break;
        }
        on_progress(ReplaceProgress {
            done_files: idx,
            total_files,
            current_file: file.relative_path.clone(),
        });
        match undo_one_disk_file(file, &canon_worktree, &batch_dir, dirty_paths) {
            Ok(canon) => summary.restored_files.push(canon),
            Err(reason) => summary.skipped_files.push(SkippedFile {
                file_path: canon_worktree.join(&file.relative_path),
                relative_path: file.relative_path.clone(),
                reason,
            }),
        }
    }
    on_progress(ReplaceProgress {
        done_files: total_files,
        total_files,
        current_file: String::new(),
    });

    if !summary.cancelled {
        manifest.restored_at_ms = Some(now_unix_ms());
        if let Ok(json) = serde_json::to_vec_pretty(&manifest) {
            let _ = write_private_file_atomic(&batch_dir, "manifest.json", &json);
        }
    }
    summary
}

/// Prune replace backups older than 7 days or beyond [`REPLACE_BACKUP_MAX_COUNT`].
pub fn prune_replace_backups(backup_dir: &Path, keep_id: Option<&str>) {
    let Ok(meta) = fs::symlink_metadata(backup_dir) else { return };
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return;
    }
    let Ok(entries) = fs::read_dir(backup_dir) else { return };
    let (now_ms, max_age_ms) = (now_unix_ms(), REPLACE_BACKUP_MAX_AGE_SECS * 1000);
    let mut kept: Vec<(u64, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue };
        if !is_valid_batch_id(&name) {
            continue;
        }
        if keep_id == Some(name.as_str()) {
            kept.push((u64::MAX, name, entry.path()));
            continue;
        }
        let created_ms = read_private_file(&entry.path(), "manifest.json")
            .ok()
            .and_then(|b| serde_json::from_slice::<ReplaceBackupManifest>(&b).ok())
            .map(|m| m.created_at_ms)
            .or_else(|| name.split('-').next().and_then(|s| s.parse::<u64>().ok()))
            .unwrap_or(0);
        if now_ms.saturating_sub(created_ms) > max_age_ms {
            let _ = fs::remove_dir_all(entry.path());
        } else {
            kept.push((created_ms, name, entry.path()));
        }
    }
    kept.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (_, name, path) in kept.into_iter().skip(REPLACE_BACKUP_MAX_COUNT) {
        if keep_id != Some(name.as_str()) {
            let _ = fs::remove_dir_all(path);
        }
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

fn is_valid_batch_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_valid_blob_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name.ends_with(".orig")
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.')
}

fn is_safe_relative_path(path: &Path) -> bool {
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            _ => return false,
        }
    }
    has_normal
}

fn is_protected_vcs_relative(rel: &Path) -> bool {
    rel.components().any(|c| matches!(c, Component::Normal(n) if n == ".git" || n == ".jj"))
}

/// Resolve `path` and verify it stays strictly within `canon_worktree` and out
/// of `.git` / `.jj`. Returns `(canonical_path, relative_path)`.
pub fn resolve_contained_path(
    canon_worktree: &Path,
    path: &Path,
) -> Result<(PathBuf, PathBuf), SkipReason> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(SkipReason::FileChangedSinceSearch);
        }
        Err(e) => return Err(SkipReason::IoError(e.to_string())),
    };
    let is_symlink = meta.file_type().is_symlink();
    let canon = match fs::canonicalize(path) {
        Ok(c) => c,
        Err(e) if is_symlink && e.kind() == io::ErrorKind::NotFound => {
            return Err(SkipReason::DanglingSymlink);
        }
        Err(e) => return Err(SkipReason::IoError(e.to_string())),
    };
    let Ok(rel) = canon.strip_prefix(canon_worktree).map(Path::to_path_buf) else {
        return Err(if is_symlink || has_symlink_ancestor(canon_worktree, path) {
            SkipReason::SymlinkOutsideWorktree
        } else {
            SkipReason::OutsideWorktree
        });
    };
    if !is_safe_relative_path(&rel) {
        return Err(SkipReason::NotARegularFile);
    }
    if is_protected_vcs_relative(&rel) {
        return Err(SkipReason::ProtectedVcsPath);
    }
    Ok((canon, rel))
}

fn has_symlink_ancestor(canon_worktree: &Path, path: &Path) -> bool {
    let mut cur = path.to_path_buf();
    while let Some(parent) = cur.parent() {
        if fs::symlink_metadata(&cur).is_ok_and(|m| m.file_type().is_symlink()) {
            return true;
        }
        if parent == canon_worktree || parent == cur {
            break;
        }
        cur = parent.to_path_buf();
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    dev: u64,
    ino: u64,
    mode: u32,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
}

impl FileIdentity {
    fn same_content_identity(&self, other: &Self) -> bool {
        self.dev == other.dev
            && self.ino == other.ino
            && self.size == other.size
            && self.mtime == other.mtime
            && self.mtime_nsec == other.mtime_nsec
    }
}

#[cfg(unix)]
mod unix_io {
    use super::*;
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;

    fn cstr(s: &std::ffi::OsStr) -> Result<CString, SkipReason> {
        CString::new(s.as_bytes()).map_err(|_| SkipReason::IoError("path contains NUL byte".into()))
    }

    fn map_open_error(err: io::Error) -> SkipReason {
        match err.raw_os_error() {
            Some(libc::ELOOP) => SkipReason::SymlinkOutsideWorktree,
            Some(libc::ENOENT) => SkipReason::FileChangedSinceSearch,
            Some(libc::EACCES | libc::EPERM | libc::EROFS) => SkipReason::ReadOnly,
            Some(libc::ENOTDIR | libc::EISDIR) => SkipReason::NotARegularFile,
            _ => SkipReason::IoError(err.to_string()),
        }
    }

    fn openat_fd(dir: RawFd, name: &CString, flags: libc::c_int) -> Result<OwnedFd, SkipReason> {
        let fd = unsafe { libc::openat(dir, name.as_ptr(), flags) };
        if fd < 0 {
            Err(map_open_error(io::Error::last_os_error()))
        } else {
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        }
    }

    fn open_parent_dir(
        canon_worktree: &Path,
        rel_path: &Path,
    ) -> Result<(OwnedFd, CString), SkipReason> {
        let root_c = cstr(canon_worktree.as_os_str())?;
        let root_fd = unsafe {
            libc::open(root_c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)
        };
        if root_fd < 0 {
            return Err(SkipReason::IoError(io::Error::last_os_error().to_string()));
        }
        let mut cur_fd = unsafe { OwnedFd::from_raw_fd(root_fd) };
        let comps: Vec<_> = rel_path
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s),
                _ => None,
            })
            .collect();
        let Some((file_name, dirs)) = comps.split_last() else {
            return Err(SkipReason::NotARegularFile);
        };
        let dir_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        for dir in dirs {
            cur_fd = openat_fd(cur_fd.as_raw_fd(), &cstr(dir)?, dir_flags)?;
        }
        Ok((cur_fd, cstr(file_name)?))
    }

    #[allow(clippy::unnecessary_cast)]
    fn stat_to_identity(st: &libc::stat) -> Result<FileIdentity, SkipReason> {
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(SkipReason::NotARegularFile);
        }
        Ok(FileIdentity {
            dev: st.st_dev as u64,
            ino: st.st_ino as u64,
            mode: (st.st_mode as u32) & 0o7777,
            size: st.st_size.max(0) as u64,
            mtime: st.st_mtime as i64,
            mtime_nsec: st.st_mtime_nsec as i64,
        })
    }

    fn fstat_identity(fd: RawFd) -> Result<FileIdentity, SkipReason> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return Err(SkipReason::IoError(io::Error::last_os_error().to_string()));
        }
        stat_to_identity(&st)
    }

    pub(super) fn read_contained_file(
        canon_worktree: &Path,
        rel_path: &Path,
    ) -> Result<(Vec<u8>, FileIdentity), SkipReason> {
        let (parent_fd, file_c) = open_parent_dir(canon_worktree, rel_path)?;
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        let owned = openat_fd(parent_fd.as_raw_fd(), &file_c, flags)?;
        let id = fstat_identity(owned.as_raw_fd())?;
        if id.size > MAX_REPLACE_FILE_BYTES {
            return Err(SkipReason::TooLarge);
        }
        let mut bytes = Vec::with_capacity((id.size as usize).min(1024 * 1024));
        fs::File::from(owned)
            .take(MAX_REPLACE_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| SkipReason::IoError(e.to_string()))?;
        if bytes.len() as u64 > MAX_REPLACE_FILE_BYTES {
            return Err(SkipReason::TooLarge);
        }
        Ok((bytes, id))
    }

    pub(super) fn write_contained_file_atomic(
        canon_worktree: &Path,
        rel_path: &Path,
        bytes: &[u8],
        expected: &FileIdentity,
    ) -> Result<(), SkipReason> {
        let (parent_fd, file_c) = open_parent_dir(canon_worktree, rel_path)?;
        // Verify write permission on the file itself so rename cannot replace a read-only file.
        let wr_flags = libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        let check_owned = openat_fd(parent_fd.as_raw_fd(), &file_c, wr_flags)?;
        let cur_id = fstat_identity(check_owned.as_raw_fd())?;
        drop(check_owned);
        if !cur_id.same_content_identity(expected) {
            return Err(SkipReason::FileChangedSinceSearch);
        }

        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let base_name = rel_path.file_name().unwrap_or_default().to_string_lossy();
        let (tmp_c, tmp_fd) = loop {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos =
                SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
            let tmp_c = CString::new(format!(
                ".{base_name}.tempest-replace.{}.{n}.{nanos}.tmp",
                std::process::id()
            ))
            .map_err(|_| SkipReason::IoError("invalid temp filename".into()))?;
            let fd = unsafe {
                libc::openat(
                    parent_fd.as_raw_fd(),
                    tmp_c.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if fd >= 0 {
                break (tmp_c, unsafe { OwnedFd::from_raw_fd(fd) });
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::AlreadyExists || n >= 1000 {
                return Err(map_open_error(err));
            }
        };

        let result = (|| -> Result<(), SkipReason> {
            let mut tmp_file = fs::File::from(tmp_fd);
            tmp_file.write_all(bytes).map_err(|e| SkipReason::IoError(e.to_string()))?;
            if unsafe { libc::fchmod(tmp_file.as_raw_fd(), expected.mode as libc::mode_t) } != 0 {
                return Err(SkipReason::IoError(io::Error::last_os_error().to_string()));
            }
            tmp_file.sync_all().map_err(|e| SkipReason::IoError(e.to_string()))?;
            drop(tmp_file);

            let mut final_st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe {
                libc::fstatat(
                    parent_fd.as_raw_fd(),
                    file_c.as_ptr(),
                    &mut final_st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } != 0
            {
                return Err(map_open_error(io::Error::last_os_error()));
            }
            if !stat_to_identity(&final_st)?.same_content_identity(expected) {
                return Err(SkipReason::FileChangedSinceSearch);
            }
            if unsafe {
                libc::renameat(
                    parent_fd.as_raw_fd(),
                    tmp_c.as_ptr(),
                    parent_fd.as_raw_fd(),
                    file_c.as_ptr(),
                )
            } != 0
            {
                return Err(map_open_error(io::Error::last_os_error()));
            }
            unsafe {
                let _ = libc::fsync(parent_fd.as_raw_fd());
            }
            Ok(())
        })();

        if result.is_err() {
            unsafe {
                let _ = libc::unlinkat(parent_fd.as_raw_fd(), tmp_c.as_ptr(), 0);
            }
        }
        result
    }
}

#[cfg(unix)]
use unix_io::{read_contained_file, write_contained_file_atomic};

fn ensure_private_dir(dir: &Path) -> Result<(), SkipReason> {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    match fs::symlink_metadata(dir) {
        Ok(m) if !m.file_type().is_symlink() && m.is_dir() => {}
        Ok(_) => {
            return Err(SkipReason::IoError(format!("{} is not a real directory", dir.display())));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(dir).map_err(|e| SkipReason::IoError(e.to_string()))?;
        }
        Err(e) => return Err(SkipReason::IoError(e.to_string())),
    }
    #[cfg(unix)]
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    Ok(())
}

fn ensure_batch_dir(backup_root: &Path, batch_id: &str) -> Result<PathBuf, SkipReason> {
    ensure_private_dir(backup_root)?;
    let dir = backup_root.join(batch_id);
    ensure_private_dir(&dir)?;
    Ok(dir)
}

fn write_private_file(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), SkipReason> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;

    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    let mut file = opts.open(dir.join(name)).map_err(|e| SkipReason::IoError(e.to_string()))?;
    file.write_all(bytes).map_err(|e| SkipReason::IoError(e.to_string()))?;
    file.sync_all().map_err(|e| SkipReason::IoError(e.to_string()))?;
    Ok(())
}

fn write_private_file_atomic(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), SkipReason> {
    let tmp = format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple());
    write_private_file(dir, &tmp, bytes)?;
    let (from, to) = (dir.join(&tmp), dir.join(name));
    if let Err(err) = fs::rename(&from, &to) {
        let _ = fs::remove_file(&from);
        return Err(SkipReason::IoError(err.to_string()));
    }
    Ok(())
}

fn read_private_file(dir: &Path, name: &str) -> Result<Vec<u8>, SkipReason> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;

    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = opts.open(dir.join(name)).map_err(|e| SkipReason::IoError(e.to_string()))?;
    let meta = file.metadata().map_err(|e| SkipReason::IoError(e.to_string()))?;
    if !meta.is_file() {
        return Err(SkipReason::NotARegularFile);
    }
    if meta.len() > MAX_REPLACE_FILE_BYTES {
        return Err(SkipReason::TooLarge);
    }
    let mut bytes = Vec::new();
    file.take(MAX_REPLACE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| SkipReason::IoError(e.to_string()))?;
    if bytes.len() as u64 > MAX_REPLACE_FILE_BYTES {
        return Err(SkipReason::TooLarge);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn q(text: &str, is_regex: bool, case_sensitive: bool) -> Query {
        Query { text: text.into(), is_regex, case_sensitive }
    }

    fn line_t(num: u32, text: Option<&str>, subs: &[(usize, (usize, usize))]) -> LineReplaceTarget {
        LineReplaceTarget {
            line_number: num,
            expected_line_text: text.map(str::to_owned),
            submatches: subs.to_vec(),
        }
    }

    fn file_t(
        path: &Path,
        sha: Option<String>,
        lines: Vec<LineReplaceTarget>,
    ) -> FileReplaceTarget {
        FileReplaceTarget { file_path: path.to_path_buf(), expected_sha256: sha, lines }
    }

    fn run_replace(
        wt: &Path,
        backup_dir: Option<&Path>,
        query: &Query,
        replacement: &str,
        targets: &[FileReplaceTarget],
    ) -> ReplaceSummary {
        let watches = HashMap::new();
        let opts = ReplaceOptions {
            worktree: wt,
            query,
            replacement,
            backup_dir,
            cancel: None,
            dirty_watches: &watches,
        };
        apply_replace_with_progress(targets, &opts, &mut |_| {})
    }

    #[test]
    fn preserves_crlf_lf_mixed_and_no_trailing_newline() {
        let dir = tempfile::tempdir().unwrap();
        let (crlf, lf, mixed) =
            (dir.path().join("crlf.txt"), dir.path().join("lf.txt"), dir.path().join("mixed.txt"));
        fs::write(&crlf, b"foo one\r\nfoo two").unwrap();
        fs::write(&lf, b"foo one\nfoo two\n").unwrap();
        fs::write(&mixed, b"foo one\r\nfoo two\nfoo three").unwrap();

        let query = q("foo", false, true);
        let resolver = PathResolver::default();
        if resolver.resolve("rg", None).is_err() {
            return;
        }
        let found = search_with_snapshots(
            dir.path(),
            &query,
            &resolver,
            &HashMap::new(),
            &AtomicBool::new(false),
        );
        let targets: Vec<_> = found
            .files
            .iter()
            .filter(|f| f.skip_reason.is_none())
            .map(|f| {
                file_t(
                    Path::new(&f.file_path),
                    f.sha256.clone(),
                    f.lines
                        .iter()
                        .map(|l| {
                            line_t(
                                l.line_number,
                                Some(&l.line_text),
                                &l.submatches.iter().copied().enumerate().collect::<Vec<_>>(),
                            )
                        })
                        .collect(),
                )
            })
            .collect();
        let summary = run_replace(dir.path(), None, &query, "bar", &targets);
        assert_eq!(summary.total_matches_replaced, 7);
        assert!(summary.skipped_files.is_empty());
        assert_eq!(fs::read(&crlf).unwrap(), b"bar one\r\nbar two");
        assert_eq!(fs::read(&lf).unwrap(), b"bar one\nbar two\n");
        assert_eq!(fs::read(&mixed).unwrap(), b"bar one\r\nbar two\nbar three");
    }

    #[test]
    fn preserves_utf8_bom_and_utf16_bom_encodings() {
        let dir = tempfile::tempdir().unwrap();
        let (u8_bom, u16_le, u16_be) = (
            dir.path().join("utf8_bom.txt"),
            dir.path().join("utf16_le.txt"),
            dir.path().join("utf16_be.txt"),
        );
        let u8_bytes = [b"\xef\xbb\xbf".as_slice(), b"needle first\r\nsecond needle"].concat();
        fs::write(&u8_bom, &u8_bytes).unwrap();
        fs::write(&u16_le, encode_text("needle one\r\nneedle two\r\n", TextEncoding::Utf16Le))
            .unwrap();
        fs::write(&u16_be, encode_text("needle alpha\n", TextEncoding::Utf16Be)).unwrap();

        let targets = vec![
            file_t(
                &u8_bom,
                Some(sha256_hex(&u8_bytes)),
                vec![
                    line_t(1, Some("needle first"), &[(0, (0, 6))]),
                    line_t(2, Some("second needle"), &[(0, (7, 13))]),
                ],
            ),
            file_t(
                &u16_le,
                None,
                vec![
                    line_t(1, Some("needle one"), &[(0, (0, 6))]),
                    line_t(2, Some("needle two"), &[(0, (0, 6))]),
                ],
            ),
            file_t(&u16_be, None, vec![line_t(1, Some("needle alpha"), &[(0, (0, 6))])]),
        ];
        let summary = run_replace(dir.path(), None, &q("needle", false, true), "pin", &targets);
        assert_eq!(summary.total_matches_replaced, 5);
        assert!(summary.skipped_files.is_empty());
        assert_eq!(fs::read(&u8_bom).unwrap(), b"\xef\xbb\xbfpin first\r\nsecond pin");
        assert_eq!(
            fs::read(&u16_le).unwrap(),
            encode_text("pin one\r\npin two\r\n", TextEncoding::Utf16Le)
        );
        assert_eq!(fs::read(&u16_be).unwrap(), encode_text("pin alpha\n", TextEncoding::Utf16Be));
    }

    #[test]
    fn skips_non_utf8_utf32_and_binary_files() {
        let dir = tempfile::tempdir().unwrap();
        let (latin1, binary, utf32) = (
            dir.path().join("latin1.txt"),
            dir.path().join("bin.dat"),
            dir.path().join("utf32.txt"),
        );
        let (latin1_b, bin_b, utf32_b) =
            (b"caf\xe9 needle\n", b"needle\0\x01\x02\n", [0xFF, 0xFE, 0, 0, b'a', 0, 0, 0]);
        fs::write(&latin1, latin1_b).unwrap();
        fs::write(&binary, bin_b).unwrap();
        fs::write(&utf32, utf32_b).unwrap();

        let targets: Vec<_> = [&latin1, &binary, &utf32]
            .iter()
            .map(|p| file_t(p, None, vec![line_t(1, None, &[(0, (0, 6))])]))
            .collect();
        let summary = run_replace(dir.path(), None, &q("needle", false, true), "pin", &targets);
        assert!(summary.replaced_files.is_empty());
        assert_eq!(
            summary.skipped_files.iter().map(|s| &s.reason).collect::<Vec<_>>(),
            vec![
                &SkipReason::UnsupportedEncoding,
                &SkipReason::BinaryFile,
                &SkipReason::UnsupportedEncoding
            ]
        );
        assert_eq!(fs::read(&latin1).unwrap(), latin1_b);
        assert_eq!(fs::read(&binary).unwrap(), bin_b);
        assert_eq!(fs::read(&utf32).unwrap(), utf32_b);
    }

    #[test]
    fn skips_file_changed_between_search_and_replace_without_half_rewriting() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b, c) =
            (dir.path().join("a.txt"), dir.path().join("b.txt"), dir.path().join("c.txt"));
        fs::write(&a, "needle 1\nneedle 2\n").unwrap();
        fs::write(&b, "needle 1\nneedle 2\n").unwrap();
        let orig_hash = sha256_hex(b"needle 1\nneedle 2\n");
        fs::write(&a, "needle 1\nchanged line\n").unwrap();

        let two_lines = vec![
            line_t(1, Some("needle 1"), &[(0, (0, 6))]),
            line_t(2, Some("needle 2"), &[(0, (0, 6))]),
        ];
        let query = q("needle", false, true);
        let s = run_replace(
            dir.path(),
            None,
            &query,
            "pin",
            &[
                file_t(&a, Some(orig_hash.clone()), two_lines.clone()),
                file_t(&b, Some(orig_hash), two_lines),
            ],
        );
        assert_eq!(s.replaced_files.len(), 1);
        assert_eq!(s.skipped_files[0].reason, SkipReason::FileChangedSinceSearch);
        assert_eq!(fs::read_to_string(&a).unwrap(), "needle 1\nchanged line\n");
        assert_eq!(fs::read_to_string(&b).unwrap(), "pin 1\npin 2\n");

        // Even without expected_sha256, if line 2 no longer matches, line 1 is NOT half-rewritten.
        fs::write(&c, "needle 1\nno match here\n").unwrap();
        let stale = run_replace(
            dir.path(),
            None,
            &query,
            "pin",
            &[file_t(
                &c,
                None,
                vec![line_t(1, None, &[(0, (0, 6))]), line_t(2, None, &[(0, (0, 6))])],
            )],
        );
        assert!(stale.replaced_files.is_empty());
        assert_eq!(stale.skipped_files[0].reason, SkipReason::MatchNoLongerPresent);
        assert_eq!(fs::read_to_string(&c).unwrap(), "needle 1\nno match here\n");
    }

    #[test]
    fn handles_overlapping_and_zero_width_regex_matches() {
        let dir = tempfile::tempdir().unwrap();
        let (overlap, zw) = (dir.path().join("overlap.txt"), dir.path().join("zw.txt"));
        fs::write(&overlap, "ababa\n").unwrap();
        fs::write(&zw, "hello\nworld\n").unwrap();

        let q_ov = q("aba", true, true);
        assert_eq!(CompiledQuery::compile(&q_ov).unwrap().find_line_matches("ababa"), vec![(0, 3)]);
        let s1 = run_replace(
            dir.path(),
            None,
            &q_ov,
            "X",
            &[file_t(&overlap, None, vec![line_t(1, Some("ababa"), &[(0, (0, 3))])])],
        );
        assert_eq!(s1.total_matches_replaced, 1);
        assert_eq!(fs::read_to_string(&overlap).unwrap(), "Xba\n");

        let s2 = run_replace(
            dir.path(),
            None,
            &q("^", true, true),
            "> ",
            &[file_t(
                &zw,
                None,
                vec![
                    line_t(1, Some("hello"), &[(0, (0, 0))]),
                    line_t(2, Some("world"), &[(0, (0, 0))]),
                ],
            )],
        );
        assert_eq!(s2.total_matches_replaced, 2);
        assert_eq!(fs::read_to_string(&zw).unwrap(), "> hello\n> world\n");

        let c_star = CompiledQuery::compile(&q("a*", true, true)).unwrap();
        assert_eq!(c_star.find_line_matches("abc"), vec![(0, 1), (2, 2), (3, 3)]);
        let (out, count) =
            c_star.replace_line_selected("abc", &[(1, (2, 2)), (2, (3, 3))], "|").unwrap();
        assert_eq!((out.as_str(), count), ("ab|c|", 2));
    }

    #[test]
    fn expands_capture_groups_in_regex_and_keeps_literal_dollar_in_plain_and_escaped() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("caps.txt");
        fs::write(&file, "user_42 = alice\n").unwrap();

        let q_re = q(r"(?P<prefix>user)_(\d+) = (?P<name>\w+)", true, true);
        let s1 = run_replace(
            dir.path(),
            None,
            &q_re,
            "${name} ($$id=$2, $1)",
            &[file_t(&file, None, vec![line_t(1, Some("user_42 = alice"), &[(0, (0, 15))])])],
        );
        assert_eq!(s1.total_matches_replaced, 1);
        assert_eq!(fs::read_to_string(&file).unwrap(), "alice ($id=42, user)\n");

        let s2 = run_replace(
            dir.path(),
            None,
            &q("alice", false, true),
            "$1_${name}_$$",
            &[file_t(&file, None, vec![line_t(1, Some("alice ($id=42, user)"), &[(0, (0, 5))])])],
        );
        assert_eq!(s2.total_matches_replaced, 1);
        assert_eq!(fs::read_to_string(&file).unwrap(), "$1_${name}_$$ ($id=42, user)\n");
    }

    #[test]
    fn preserves_permissions_and_refuses_read_only_files() {
        let dir = tempfile::tempdir().unwrap();
        let (script, ro) = (dir.path().join("run.sh"), dir.path().join("locked.txt"));
        fs::write(&script, "#!/bin/sh\necho old\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o750)).unwrap();
        fs::write(&ro, "old value\n").unwrap();
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o444)).unwrap();

        let summary = run_replace(
            dir.path(),
            None,
            &q("old", false, true),
            "new",
            &[
                file_t(&script, None, vec![line_t(2, Some("echo old"), &[(0, (5, 8))])]),
                file_t(&ro, None, vec![line_t(1, Some("old value"), &[(0, (0, 3))])]),
            ],
        );
        assert_eq!(summary.replaced_files.len(), 1);
        assert_eq!(summary.skipped_files[0].reason, SkipReason::ReadOnly);
        assert_eq!(fs::read_to_string(&script).unwrap(), "#!/bin/sh\necho new\n");
        assert_eq!(fs::metadata(&script).unwrap().permissions().mode() & 0o777, 0o750);
        assert_eq!(fs::read_to_string(&ro).unwrap(), "old value\n");
        let _ = fs::set_permissions(&ro, fs::Permissions::from_mode(0o644));
    }

    #[test]
    fn symlinks_outside_worktree_and_dangling_are_skipped_while_internal_stays_contained() {
        let root = tempfile::tempdir().unwrap();
        let (wt, outside) = (root.path().join("wt"), root.path().join("outside"));
        fs::create_dir_all(&wt).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let secret = outside.join("secret.txt");
        fs::write(&secret, "needle secret\n").unwrap();
        let escape_link = wt.join("escape.txt");
        std::os::unix::fs::symlink(&secret, &escape_link).unwrap();
        let escape_dir = wt.join("escape_dir");
        std::os::unix::fs::symlink(&outside, &escape_dir).unwrap();
        let dangling = wt.join("dangling.txt");
        std::os::unix::fs::symlink(wt.join("missing.txt"), &dangling).unwrap();
        let inside_real = wt.join("real.txt");
        fs::write(&inside_real, "needle inside\n").unwrap();
        let inside_link = wt.join("alias.txt");
        std::os::unix::fs::symlink(&inside_real, &inside_link).unwrap();

        let targets: Vec<_> =
            [escape_link, escape_dir.join("secret.txt"), dangling, inside_link.clone()]
                .iter()
                .map(|p| file_t(p, None, vec![line_t(1, None, &[(0, (0, 6))])]))
                .collect();
        let summary = run_replace(&wt, None, &q("needle", false, true), "pin", &targets);
        assert_eq!(summary.replaced_files.len(), 1);
        assert_eq!(
            summary.skipped_files.iter().map(|s| &s.reason).collect::<Vec<_>>(),
            vec![
                &SkipReason::SymlinkOutsideWorktree,
                &SkipReason::SymlinkOutsideWorktree,
                &SkipReason::DanglingSymlink,
            ]
        );
        assert_eq!(fs::read_to_string(&secret).unwrap(), "needle secret\n");
        assert!(fs::symlink_metadata(&inside_link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&inside_real).unwrap(), "pin inside\n");
    }

    #[test]
    fn undo_restores_unchanged_files_and_refuses_files_modified_after_replace() {
        let root = tempfile::tempdir().unwrap();
        let (wt, backups) = (root.path().join("wt"), root.path().join("replace-backups"));
        fs::create_dir_all(&wt).unwrap();

        let (a, b) = (wt.join("a.txt"), wt.join("b.txt"));
        fs::write(&a, b"\xef\xbb\xbfold a\r\n").unwrap();
        fs::set_permissions(&a, fs::Permissions::from_mode(0o640)).unwrap();
        fs::write(&b, "old b\n").unwrap();

        let summary = run_replace(
            &wt,
            Some(&backups),
            &q("old", false, true),
            "new",
            &[
                file_t(&a, None, vec![line_t(1, Some("old a"), &[(0, (0, 3))])]),
                file_t(&b, None, vec![line_t(1, Some("old b"), &[(0, (0, 3))])]),
            ],
        );
        let batch_id = summary.backup_id.expect("backup recorded");
        assert_eq!(list_replace_backups(&backups, &wt).len(), 1);

        fs::write(&b, "user edit after replace\n").unwrap();
        let undo = undo_replace_batch(&backups, &batch_id, &wt, &HashSet::new(), None, &mut |_| {});
        assert_eq!((undo.error, undo.restored_files.len(), undo.skipped_files.len()), (None, 1, 1));
        assert_eq!(undo.skipped_files[0].reason, SkipReason::ChangedSinceReplace);
        assert_eq!(fs::read(&a).unwrap(), b"\xef\xbb\xbfold a\r\n");
        assert_eq!(fs::metadata(&a).unwrap().permissions().mode() & 0o777, 0o640);
        assert_eq!(fs::read_to_string(&b).unwrap(), "user edit after replace\n");
    }

    #[test]
    fn selective_submatch_preview_cancel_dirty_watch_vcs_protection_and_pruning() {
        let compiled = CompiledQuery::compile(&q("foo", false, true)).unwrap();
        let preview = compiled.preview_line("foo + foo + foo", &[0, 2], 2, "barbaz").unwrap();
        assert_eq!(preview.after, "barbaz + foo + barbaz");
        assert_eq!((preview.before_range, preview.after_range), ((12, 15), (15, 21)));

        let root = tempfile::tempdir().unwrap();
        let (wt, backups) = (root.path().join("wt"), root.path().join("backups"));
        fs::create_dir_all(wt.join(".git")).unwrap();
        let (a, b, git_cfg, live) =
            (wt.join("a.txt"), wt.join("b.txt"), wt.join(".git/config"), wt.join("live.txt"));
        for p in [&a, &b, &git_cfg, &live] {
            fs::write(p, "old\n").unwrap();
        }
        let query = q("old", false, true);

        // Cancel stops remaining files while keeping completed files undoable.
        let cancel = AtomicBool::new(false);
        let watches = HashMap::new();
        let opts = ReplaceOptions {
            worktree: &wt,
            query: &query,
            replacement: "new",
            backup_dir: Some(&backups),
            cancel: Some(&cancel),
            dirty_watches: &watches,
        };
        let s_cancel = apply_replace_with_progress(
            &[
                file_t(&a, None, vec![line_t(1, Some("old"), &[(0, (0, 3))])]),
                file_t(&b, None, vec![line_t(1, Some("old"), &[(0, (0, 3))])]),
            ],
            &opts,
            &mut |p| {
                if p.done_files == 0 {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
        );
        assert!(s_cancel.cancelled && s_cancel.replaced_files.len() == 1);
        assert_eq!(fs::read_to_string(&b).unwrap(), "old\n");
        let undo = undo_replace_batch(
            &backups,
            s_cancel.backup_id.as_deref().unwrap(),
            &wt,
            &HashSet::new(),
            None,
            &mut |_| {},
        );
        assert_eq!(undo.restored_files.len(), 1);
        assert_eq!(fs::read_to_string(&a).unwrap(), "old\n");

        // Protected .git path and dirty watch skip safely.
        let mut dirty_watches = HashMap::new();
        dirty_watches.insert(
            fs::canonicalize(&live).unwrap(),
            (Arc::new(AtomicBool::new(true)), Arc::new(AtomicU64::new(1)), 1),
        );
        let opts2 = ReplaceOptions {
            worktree: &wt,
            query: &query,
            replacement: "new",
            backup_dir: None,
            cancel: None,
            dirty_watches: &dirty_watches,
        };
        let s2 = apply_replace_with_progress(
            &[
                file_t(&git_cfg, None, vec![line_t(1, Some("old"), &[(0, (0, 3))])]),
                file_t(&live, None, vec![line_t(1, Some("old"), &[(0, (0, 3))])]),
            ],
            &opts2,
            &mut |_| {},
        );
        assert_eq!(
            s2.skipped_files.iter().map(|s| &s.reason).collect::<Vec<_>>(),
            vec![&SkipReason::ProtectedVcsPath, &SkipReason::EditorBecameDirty]
        );

        // In-memory replace preserves CRLF/no-newline and checks SHA-256.
        let buf = "old 1\r\nold 2";
        let hash = sha256_hex(buf.as_bytes());
        assert_eq!(
            apply_replace_in_memory(
                buf,
                &query,
                "new",
                &[line_t(2, Some("old 2"), &[(0, (0, 3))])],
                Some(&hash),
            )
            .unwrap(),
            ("old 1\r\nnew 2".into(), 1)
        );
        assert_eq!(
            apply_replace_in_memory("mutated", &query, "new", &[], Some(&hash)),
            Err(SkipReason::FileChangedSinceSearch)
        );

        // Backup pruning enforces REPLACE_BACKUP_MAX_COUNT.
        let now = now_unix_ms();
        let wt_str = fs::canonicalize(&wt).unwrap().to_string_lossy().into_owned();
        for i in 0..(REPLACE_BACKUP_MAX_COUNT + 5) {
            let id = format!("{}-batch{i:02}", now - ((i as u64) * 1000));
            let dir = backups.join(&id);
            fs::create_dir_all(&dir).unwrap();
            let m = ReplaceBackupManifest {
                id,
                worktree: wt_str.clone(),
                created_at_ms: now - ((i as u64) * 1000),
                query_text: "old".into(),
                replacement: "new".into(),
                is_regex: false,
                case_sensitive: true,
                total_matches: 1,
                restored_at_ms: None,
                files: Vec::new(),
            };
            fs::write(dir.join("manifest.json"), serde_json::to_vec(&m).unwrap()).unwrap();
        }
        prune_replace_backups(&backups, None);
        assert_eq!(list_replace_backups(&backups, &wt).len(), REPLACE_BACKUP_MAX_COUNT);
    }
}
