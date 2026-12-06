//! Safe, atomic replace-across-files engine and durable undo backup store.
//!
//! All I/O runs synchronously here and is called from a background executor.
//! Replacements are computed from each file as it stands at commit time using
//! pinned directory descriptors (`openat`/`O_NOFOLLOW`), macOS `RENAME_SWAP`
//! conflict-preserving commits, ACL/ownership checks, and a write-ahead undo
//! journal so no data is ever lost even on concurrent saves or interruption.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::PathResolver;

use super::{MAX_RESULTS, Query, SearchResult, search_with_cancel};

pub const MAX_REPLACE_FILE_BYTES: u64 = 20 * 1024 * 1024;
pub const MAX_LINES_PER_FILE: usize = 50;
pub const MAX_MATCHES_PER_LINE: usize = 100;
pub const MAX_TOTAL_OCCURRENCES: usize = 2_000;
pub const MAX_PREVIEW_LINE_BYTES: usize = 400;
pub const MAX_STORED_LINE_BYTES: usize = 4_096;
pub const REPLACE_BACKUP_MAX_AGE_SECS: u64 = 7 * 24 * 60 * 60;
pub const REPLACE_BACKUP_MAX_COUNT: usize = 20;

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
    UnsupportedPermissions(String),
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
            Self::UnsupportedPermissions(why) => write!(f, "cannot preserve permissions ({why})"),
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
        return decode_utf16(rest, true).map(|t| (t, TextEncoding::Utf16Le));
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16(rest, false).map(|t| (t, TextEncoding::Utf16Be));
    }
    if bytes.contains(&0) {
        return Err(SkipReason::BinaryFile);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| SkipReason::UnsupportedEncoding)?;
    Ok((text.to_owned(), TextEncoding::Utf8))
}

fn decode_utf16(rest: &[u8], le: bool) -> Result<String, SkipReason> {
    if !rest.len().is_multiple_of(2) {
        return Err(SkipReason::UnsupportedEncoding);
    }
    let units = rest
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| if le { u16::from_le_bytes(pair) } else { u16::from_be_bytes(pair) });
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

/// Crop a long line to a bounded UTF-8 window centered around `range` so dense
/// minified files never allocate huge strings during preview rendering.
fn crop_snippet(line: &str, range: (usize, usize), max_bytes: usize) -> (String, (usize, usize)) {
    if line.len() <= max_bytes {
        return (line.to_owned(), range);
    }
    let focus_start = range.0.min(line.len());
    let focus_end = range.1.min(line.len()).max(focus_start);
    let context = max_bytes.saturating_sub(focus_end - focus_start) / 2;
    let mut win_start = focus_start.saturating_sub(context);
    while win_start > 0 && !line.is_char_boundary(win_start) {
        win_start -= 1;
    }
    let mut win_end = (win_start + max_bytes).min(line.len()).max(focus_end);
    while win_end < line.len() && !line.is_char_boundary(win_end) {
        win_end += 1;
    }
    let mut out = String::with_capacity(win_end - win_start + 6);
    let prefix = if win_start > 0 {
        out.push('…');
        '…'.len_utf8()
    } else {
        0
    };
    out.push_str(&line[win_start..win_end]);
    if win_end < line.len() {
        out.push('…');
    }
    let adj_start = prefix + focus_start.saturating_sub(win_start);
    let adj_end = (prefix + focus_end.saturating_sub(win_start)).min(out.len());
    (out, (adj_start, adj_end))
}

/// `(before_byte_range, after_byte_range)` for one occurrence on a line.
pub type MatchRangePair = ((usize, usize), (usize, usize));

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

    /// Find up to `limit` matches on `line`, returning `(matches, truncated)`.
    pub fn find_line_matches_bounded(
        &self,
        line: &str,
        limit: usize,
    ) -> (Vec<(usize, usize)>, bool) {
        let mut out = Vec::new();
        for m in self.regex.find_iter(line) {
            if out.len() >= limit {
                return (out, true);
            }
            out.push((m.start(), m.end()));
        }
        (out, false)
    }

    fn expand_caps(&self, caps: &regex::Captures<'_>, replacement: &str, out: &mut String) {
        if self.is_regex {
            caps.expand(replacement, out);
        } else {
            out.push_str(replacement);
        }
    }

    /// Compute the after-line and every match's `(before_range, after_range)` in
    /// one linear pass over `line` using sorted `selected_sorted` indices.
    pub fn preview_line_all(
        &self,
        line: &str,
        selected_sorted: &[usize],
        replacement: &str,
        max_matches: usize,
    ) -> (String, Vec<MatchRangePair>) {
        let mut after = String::with_capacity(line.len().min(MAX_PREVIEW_LINE_BYTES * 2));
        let mut ranges = Vec::new();
        let (mut cursor, mut sel_pos) = (0usize, 0usize);
        for (idx, caps) in self.regex.captures_iter(line).take(max_matches).enumerate() {
            let Some(m) = caps.get(0) else { continue };
            after.push_str(&line[cursor..m.start()]);
            let out_start = after.len();
            while sel_pos < selected_sorted.len() && selected_sorted[sel_pos] < idx {
                sel_pos += 1;
            }
            if sel_pos < selected_sorted.len() && selected_sorted[sel_pos] == idx {
                self.expand_caps(&caps, replacement, &mut after);
            } else {
                after.push_str(m.as_str());
            }
            ranges.push(((m.start(), m.end()), (out_start, after.len())));
            cursor = m.end();
        }
        after.push_str(&line[cursor..]);
        (after, ranges)
    }

    /// Preview one pre-cropped match snippet `(snippet, (local_start, local_end))` in O(snippet_len).
    pub fn preview_cropped_snippet(
        &self,
        snippet: &str,
        range: (usize, usize),
        included: bool,
        replacement: &str,
    ) -> LinePreview {
        let s = range.0.min(snippet.len());
        let e = range.1.min(snippet.len()).max(s);
        if !included {
            return LinePreview {
                before: snippet.to_owned(),
                after: snippet.to_owned(),
                before_range: (s, e),
                after_range: (s, e),
            };
        }
        let mut after = String::with_capacity(snippet.len() + replacement.len());
        after.push_str(&snippet[..s]);
        let after_start = after.len();
        if self.is_regex {
            if let Some(caps) = self.regex.captures(&snippet[s..e]) {
                caps.expand(replacement, &mut after);
            } else {
                after.push_str(replacement);
            }
        } else {
            after.push_str(replacement);
        }
        let after_end = after.len();
        after.push_str(&snippet[e..]);
        LinePreview {
            before: snippet.to_owned(),
            after,
            before_range: (s, e),
            after_range: (after_start, after_end),
        }
    }

    /// Compute a bounded preview for one focused occurrence on `line`.
    pub fn preview_line(
        &self,
        line: &str,
        selected_indices: &[usize],
        focus_index: usize,
        replacement: &str,
    ) -> Option<LinePreview> {
        let mut sorted = selected_indices.to_vec();
        sorted.sort_unstable();
        let (after_full, ranges) = self.preview_line_all(
            line,
            &sorted,
            replacement,
            focus_index.max(MAX_MATCHES_PER_LINE) + 1,
        );
        let &(before_r, after_r) = ranges.get(focus_index)?;
        let (before, before_range) = crop_snippet(line, before_r, MAX_PREVIEW_LINE_BYTES);
        let (after, after_range) = crop_snippet(&after_full, after_r, MAX_PREVIEW_LINE_BYTES);
        Some(LinePreview { before, after, before_range, after_range })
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
        let max_needed = target_map.keys().next_back().copied().unwrap_or(0);
        let captures: Vec<regex::Captures<'_>> =
            self.regex.captures_iter(line).take(max_needed + 1).collect();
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
    pub line_truncated: bool,
    pub match_snippets: Vec<(String, (usize, usize))>,
    pub submatches: Vec<(usize, usize)>,
}

impl SearchLine {
    fn from_source_line(
        line_number: u32,
        full_line: &str,
        submatches: Vec<(usize, usize)>,
    ) -> Self {
        if full_line.len() <= MAX_STORED_LINE_BYTES {
            return Self {
                line_number,
                line_text: full_line.to_owned(),
                line_truncated: false,
                match_snippets: Vec::new(),
                submatches,
            };
        }
        let (first_crop, _) = crop_snippet(
            full_line,
            submatches.first().copied().unwrap_or((0, 0)),
            MAX_PREVIEW_LINE_BYTES,
        );
        let match_snippets = submatches
            .iter()
            .map(|&r| crop_snippet(full_line, r, MAX_PREVIEW_LINE_BYTES))
            .collect();
        Self {
            line_number,
            line_text: first_crop,
            line_truncated: true,
            match_snippets,
            submatches,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileSearchGroup {
    pub file_path: String,
    pub canonical_path: Option<PathBuf>,
    pub relative_path: String,
    pub sha256: Option<String>,
    pub file_identity: Option<(u64, u64)>,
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
        lines: Vec<SearchLine>,
    ) -> Self {
        Self {
            file_path,
            canonical_path,
            relative_path,
            sha256,
            file_identity: None,
            encoding: None,
            is_unsaved_buffer: false,
            skip_reason: Some(reason),
            lines,
            hit_file_limit: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchWithSnapshots {
    pub result: SearchResult,
    pub files: Vec<FileSearchGroup>,
}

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
    let Ok(root_fd) = unix_io::open_root_dir(&canon_worktree) else {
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

    // Group rg's matches by file, preserving fallback lines for plain Find on skipped files.
    let mut by_file: BTreeMap<String, Vec<SearchLine>> = BTreeMap::new();
    for m in &raw.matches {
        by_file.entry(m.file_path.clone()).or_default().push(SearchLine::from_source_line(
            m.line_number,
            &m.line_text,
            m.submatches.clone(),
        ));
    }

    let (mut groups, mut seen_canon) = (Vec::new(), HashSet::new());
    let (mut total_lines, mut total_occurrences, mut truncated) = (0usize, 0usize, raw.truncated);

    // 1. Scan open unsaved buffers directly.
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
            let remaining_occ = MAX_TOTAL_OCCURRENCES.saturating_sub(total_occurrences);
            if remaining_occ == 0 || total_lines >= MAX_RESULTS {
                truncated = true;
                break;
            }
            let (subs, line_trunc) = compiled
                .find_line_matches_bounded(split.text, MAX_MATCHES_PER_LINE.min(remaining_occ));
            if subs.is_empty() {
                continue;
            }
            if lines.len() >= MAX_LINES_PER_FILE {
                hit_file_limit = true;
                truncated = true;
                break;
            }
            if line_trunc {
                truncated = true;
            }
            total_lines += 1;
            total_occurrences += subs.len();
            lines.push(SearchLine::from_source_line((idx + 1) as u32, split.text, subs));
        }
        if !lines.is_empty() {
            groups.push(FileSearchGroup {
                file_path: dirty_path.to_string_lossy().into_owned(),
                canonical_path: Some(canon),
                relative_path: rel_owned.to_string_lossy().into_owned(),
                sha256: Some(sha256_hex(buffer_text.as_bytes())),
                file_identity: None,
                encoding: Some(TextEncoding::Utf8),
                is_unsaved_buffer: true,
                skip_reason: None,
                lines,
                hit_file_limit,
            });
        }
    }

    // 2. Snapshot each disk file matched by ripgrep.
    for (file_path, mut rg_lines) in by_file {
        if cancel.load(Ordering::Relaxed) {
            return SearchWithSnapshots::default();
        }
        let hit_file_limit = rg_lines.len() > MAX_LINES_PER_FILE;
        if hit_file_limit {
            rg_lines.truncate(MAX_LINES_PER_FILE);
            truncated = true;
        }
        let path = PathBuf::from(&file_path);
        let rel_fallback = relative_display(&path, worktree, &canon_worktree);
        let (canon, rel_path) = match resolve_contained_path(&canon_worktree, &path) {
            Ok(resolved) => resolved,
            Err(reason) => {
                groups.push(FileSearchGroup::skipped(
                    file_path,
                    None,
                    rel_fallback,
                    None,
                    reason,
                    rg_lines,
                ));
                continue;
            }
        };
        if !seen_canon.insert(canon.clone()) {
            continue;
        }
        let rel_str = rel_path.to_string_lossy().into_owned();
        let (bytes, stat) =
            match unix_io::read_contained_from_root(&root_fd, &rel_path, MAX_REPLACE_FILE_BYTES) {
                Ok(data) => data,
                Err(reason) => {
                    groups.push(FileSearchGroup::skipped(
                        file_path,
                        Some(canon),
                        rel_str,
                        None,
                        reason,
                        rg_lines,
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
                    rg_lines,
                ));
                continue;
            }
        };

        let all_lines = split_lines_preserving_endings(&decoded);
        let (mut lines, mut seen_lines) = (Vec::new(), HashSet::new());
        for rg_line in rg_lines {
            let line_number = rg_line.line_number;
            if !seen_lines.insert(line_number) {
                continue;
            }
            let Some(split) = line_number.checked_sub(1).and_then(|i| all_lines.get(i as usize))
            else {
                continue;
            };
            let remaining_occ = MAX_TOTAL_OCCURRENCES.saturating_sub(total_occurrences);
            if remaining_occ == 0 || total_lines >= MAX_RESULTS {
                truncated = true;
                break;
            }
            let (subs, line_trunc) = compiled
                .find_line_matches_bounded(split.text, MAX_MATCHES_PER_LINE.min(remaining_occ));
            if subs.is_empty() {
                continue;
            }
            if line_trunc {
                truncated = true;
            }
            total_lines += 1;
            total_occurrences += subs.len();
            lines.push(SearchLine::from_source_line(line_number, split.text, subs));
        }
        if !lines.is_empty() {
            groups.push(FileSearchGroup {
                file_path,
                canonical_path: Some(canon),
                relative_path: rel_str,
                sha256: Some(digest),
                file_identity: Some((stat.dev, stat.ino)),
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
    /// Reviewed relative path under the canonical worktree root (when known from search).
    pub expected_relative_path: Option<PathBuf>,
    /// Reviewed `(dev, ino)` filesystem identity (when known from search).
    pub expected_identity: Option<(u64, u64)>,
    pub expected_sha256: Option<String>,
    pub lines: Vec<LineReplaceTarget>,
}

pub struct ReplaceOptions<'a> {
    pub worktree: &'a Path,
    pub query: &'a Query,
    pub replacement: &'a str,
    pub backup_dir: Option<&'a Path>,
    pub cancel: Option<&'a AtomicBool>,
    /// Live process-wide check returning true if an open editor for `canon_path`
    /// is dirty or was modified/saved after dispatch.
    pub should_abort_for_editor: Option<&'a (dyn Fn(&Path) -> bool + Send + Sync)>,
    /// Maximum input and output file size in bytes (defaults to `MAX_REPLACE_FILE_BYTES`).
    pub max_file_bytes: u64,
    /// Optional test hook invoked immediately before atomic commit of a file.
    #[cfg(test)]
    pub before_commit_hook: Option<&'a dyn Fn(&Path)>,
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
struct BatchHeader {
    id: String,
    worktree: String,
    created_at_ms: u64,
    query_text: String,
    replacement: String,
    is_regex: bool,
    case_sensitive: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
enum JournalEntry {
    Prepared { file: ReplaceBackupFile },
    Committed { relative_path: String, after_dev: u64, after_ino: u64 },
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
    #[serde(default)]
    pub restored_paths: HashSet<String>,
    pub files: Vec<ReplaceBackupFile>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaceBackupFile {
    pub relative_path: String,
    pub backup_blob: String,
    pub original_sha256: String,
    pub after_sha256: String,
    #[serde(default)]
    pub after_dev: u64,
    #[serde(default)]
    pub after_ino: u64,
    pub mode: u32,
    pub matches_replaced: usize,
}

fn relative_display(path: &Path, worktree: &Path, canon_worktree: &Path) -> String {
    path.strip_prefix(worktree)
        .or_else(|_| path.strip_prefix(canon_worktree))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string_lossy().into_owned())
}

struct ActiveBackup<'a> {
    root_fd: &'a unix_io::OwnedDirFd,
    batch_id: &'a str,
    header: &'a BatchHeader,
    batch_fd: Option<unix_io::OwnedDirFd>,
    next_blob_idx: usize,
    files: Vec<ReplaceBackupFile>,
}

impl ActiveBackup<'_> {
    fn ensure_started(&mut self) -> Result<&unix_io::OwnedDirFd, SkipReason> {
        if self.batch_fd.is_none() {
            let dir_fd = unix_io::open_private_subdir(self.root_fd, self.batch_id, true)?;
            unix_io::flock_shared(&dir_fd)?;
            let header_json =
                serde_json::to_vec(self.header).map_err(|e| SkipReason::IoError(e.to_string()))?;
            unix_io::write_private_in_dir_atomic(&dir_fd, "meta.json", &header_json)?;
            self.batch_fd = Some(dir_fd);
        }
        Ok(self.batch_fd.as_ref().expect("initialized"))
    }
}

#[allow(clippy::too_many_arguments)]
fn replace_one_disk_file(
    target: &FileReplaceTarget,
    canon: PathBuf,
    canon_worktree: &Path,
    rel_path: &Path,
    rel_str: &str,
    root_fd: &unix_io::OwnedDirFd,
    compiled: &CompiledQuery,
    options: &ReplaceOptions<'_>,
    backup: &mut Option<ActiveBackup<'_>>,
) -> Result<Option<ReplacedFile>, SkipReason> {
    if options.should_abort_for_editor.is_some_and(|f| f(&canon)) {
        return Err(SkipReason::EditorBecameDirty);
    }
    let (parent_fd, file_c) = unix_io::open_parent_dir_from_root(root_fd, rel_path)?;
    let (orig_bytes, stat) = unix_io::read_in_parent(&parent_fd, &file_c, options.max_file_bytes)?;
    if let Some((exp_dev, exp_ino)) = target.expected_identity
        && (stat.dev, stat.ino) != (exp_dev, exp_ino)
    {
        return Err(SkipReason::FileChangedSinceSearch);
    }
    let before_sha256 = sha256_hex(&orig_bytes);
    if target.expected_sha256.as_ref().is_some_and(|e| e != &before_sha256) {
        return Err(SkipReason::FileChangedSinceSearch);
    }
    let (decoded, encoding) = decode_text(&orig_bytes)?;
    let (new_text, replaced_count) =
        replace_decoded_text(&decoded, compiled, options.replacement, &target.lines)?;
    if replaced_count == 0 {
        return Ok(None);
    }
    let new_bytes = encode_text(&new_text, encoding);
    if new_bytes.len() as u64 > options.max_file_bytes {
        return Err(SkipReason::TooLarge);
    }
    let after_sha256 = sha256_hex(&new_bytes);
    if options.should_abort_for_editor.is_some_and(|f| f(&canon)) {
        return Err(SkipReason::EditorBecameDirty);
    }

    // Write backup blob and durable write-ahead journal entry BEFORE committing.
    let mut prepared_backup: Option<ReplaceBackupFile> = None;
    if let Some(bk) = backup.as_mut() {
        let blob_name = format!("{}.orig", bk.next_blob_idx);
        bk.next_blob_idx += 1;
        let dir_fd = bk.ensure_started()?;
        unix_io::write_private_in_dir(dir_fd, &blob_name, &orig_bytes)?;
        let record = ReplaceBackupFile {
            relative_path: rel_str.to_owned(),
            backup_blob: blob_name,
            original_sha256: before_sha256.clone(),
            after_sha256: after_sha256.clone(),
            after_dev: 0,
            after_ino: 0,
            mode: stat.mode,
            matches_replaced: replaced_count,
        };
        let mut line = serde_json::to_vec(&JournalEntry::Prepared { file: record.clone() })
            .map_err(|e| SkipReason::IoError(e.to_string()))?;
        line.push(b'\n');
        unix_io::append_private_in_dir(dir_fd, "journal.jsonl", &line)?;
        prepared_backup = Some(record);
    }

    #[cfg(test)]
    if let Some(hook) = options.before_commit_hook {
        hook(&canon);
    }
    unix_io::verify_root_matches_path(root_fd, canon_worktree)?;
    if options.should_abort_for_editor.is_some_and(|f| f(&canon)) {
        return Err(SkipReason::EditorBecameDirty);
    }

    let base_name = rel_path.file_name().unwrap_or_default().to_string_lossy();
    let abort_check = || options.should_abort_for_editor.is_some_and(|f| f(&canon));
    let committed_id = unix_io::commit_in_parent_atomic(
        &parent_fd,
        &file_c,
        &base_name,
        &new_bytes,
        &stat,
        &before_sha256,
        stat.mode,
        options.max_file_bytes,
        &abort_check,
    )?;

    if let (Some(bk), Some(mut rec)) = (backup.as_mut(), prepared_backup) {
        rec.after_dev = committed_id.dev;
        rec.after_ino = committed_id.ino;
        if let Some(dir_fd) = bk.batch_fd.as_ref() {
            let mut line = serde_json::to_vec(&JournalEntry::Committed {
                relative_path: rec.relative_path.clone(),
                after_dev: committed_id.dev,
                after_ino: committed_id.ino,
            })
            .unwrap_or_default();
            line.push(b'\n');
            let _ = unix_io::append_private_in_dir(dir_fd, "journal.jsonl", &line);
        }
        bk.files.push(rec);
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
    let root_fd = match unix_io::open_root_dir(&canon_worktree) {
        Ok(fd) => fd,
        Err(reason) => {
            summary.error = Some(reason.to_string());
            return summary;
        }
    };

    let backup_root_fd = match options.backup_dir {
        Some(dir) => match unix_io::open_private_dir(dir, true) {
            Ok(fd) => Some(fd),
            Err(reason) => {
                summary.error = Some(format!("Cannot initialize undo backup directory: {reason}"));
                return summary;
            }
        },
        None => None,
    };

    let now_ms = now_unix_ms();
    let batch_id = format!("{now_ms}-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let header = BatchHeader {
        id: batch_id.clone(),
        worktree: canon_worktree.to_string_lossy().into_owned(),
        created_at_ms: now_ms,
        query_text: options.query.text.clone(),
        replacement: options.replacement.to_owned(),
        is_regex: options.query.is_regex,
        case_sensitive: options.query.case_sensitive,
    };
    let mut active_backup = backup_root_fd.as_ref().map(|root_fd| ActiveBackup {
        root_fd,
        batch_id: &batch_id,
        header: &header,
        batch_fd: None,
        next_blob_idx: 0,
        files: Vec::new(),
    });
    let mut seen_rel: HashSet<PathBuf> = HashSet::new();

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

        let (canon, rel_path) = match &target.expected_relative_path {
            Some(expected_rel) => {
                if !is_safe_relative_path(expected_rel) || is_protected_vcs_relative(expected_rel) {
                    summary.skipped_files.push(SkippedFile {
                        file_path: target.file_path.clone(),
                        relative_path: rel_fallback,
                        reason: SkipReason::OutsideWorktree,
                    });
                    continue;
                }
                (canon_worktree.join(expected_rel), expected_rel.clone())
            }
            None => match resolve_contained_path(&canon_worktree, &target.file_path) {
                Ok(pair) => pair,
                Err(reason) => {
                    summary.skipped_files.push(SkippedFile {
                        file_path: target.file_path.clone(),
                        relative_path: rel_fallback,
                        reason,
                    });
                    continue;
                }
            },
        };
        if !seen_rel.insert(rel_path.clone()) {
            continue;
        }
        let rel_str = rel_path.to_string_lossy().into_owned();
        match replace_one_disk_file(
            target,
            canon,
            &canon_worktree,
            &rel_path,
            &rel_str,
            &root_fd,
            &compiled,
            options,
            &mut active_backup,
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

    if let (Some(backup_root), Some(bk)) = (options.backup_dir, active_backup)
        && let Some(dir_fd) = bk.batch_fd
    {
        let files = bk.files;
        if files.is_empty() {
            drop(dir_fd);
            if let Some(root_fd) = &backup_root_fd {
                let _ = unix_io::remove_subdir_recursive(root_fd, &batch_id);
            }
        } else {
            summary.backup_id = Some(batch_id.clone());
            let manifest = ReplaceBackupManifest {
                id: batch_id.clone(),
                worktree: header.worktree,
                created_at_ms: now_ms,
                query_text: header.query_text,
                replacement: header.replacement,
                is_regex: header.is_regex,
                case_sensitive: header.case_sensitive,
                total_matches: summary.total_matches_replaced,
                restored_at_ms: None,
                restored_paths: HashSet::new(),
                files,
            };
            let write_res = serde_json::to_vec_pretty(&manifest)
                .map_err(|e| SkipReason::IoError(e.to_string()))
                .and_then(|json| {
                    unix_io::write_private_in_dir_atomic(&dir_fd, "manifest.json", &json)
                });
            if let Err(reason) = write_res {
                summary.error = Some(format!(
                    "Files were replaced, but finalizing undo manifest failed ({reason}); recovery journal was kept."
                ));
            } else {
                drop(dir_fd);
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
    pub remaining_disk_files: usize,
    pub cancelled: bool,
    pub error: Option<String>,
}

/// Load a batch manifest from `manifest.json`, or reconstruct it from
/// `meta.json` + `journal.jsonl` if the batch was interrupted mid-run.
fn load_or_recover_manifest(
    batch_fd: &unix_io::OwnedDirFd,
    expected_id: &str,
    max_file_bytes: u64,
) -> Result<(ReplaceBackupManifest, bool), SkipReason> {
    if let Ok(bytes) = unix_io::read_private_in_dir(batch_fd, "manifest.json", max_file_bytes) {
        let m: ReplaceBackupManifest =
            serde_json::from_slice(&bytes).map_err(|_| SkipReason::BackupMissingOrCorrupt)?;
        if m.id != expected_id {
            return Err(SkipReason::BackupMissingOrCorrupt);
        }
        return Ok((m, true));
    }
    // Interrupted batch recovery from write-ahead journal.
    let meta_bytes = unix_io::read_private_in_dir(batch_fd, "meta.json", max_file_bytes)?;
    let header: BatchHeader =
        serde_json::from_slice(&meta_bytes).map_err(|_| SkipReason::BackupMissingOrCorrupt)?;
    if header.id != expected_id {
        return Err(SkipReason::BackupMissingOrCorrupt);
    }
    let journal_bytes = unix_io::read_private_in_dir(batch_fd, "journal.jsonl", max_file_bytes)?;
    let journal_str =
        std::str::from_utf8(&journal_bytes).map_err(|_| SkipReason::BackupMissingOrCorrupt)?;
    let mut by_rel: BTreeMap<String, ReplaceBackupFile> = BTreeMap::new();
    for line in journal_str.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(entry) = serde_json::from_str::<JournalEntry>(line) else { continue };
        match entry {
            JournalEntry::Prepared { file } => {
                by_rel.insert(file.relative_path.clone(), file);
            }
            JournalEntry::Committed { relative_path, after_dev, after_ino } => {
                if let Some(f) = by_rel.get_mut(&relative_path) {
                    f.after_dev = after_dev;
                    f.after_ino = after_ino;
                }
            }
        }
    }
    let files: Vec<ReplaceBackupFile> = by_rel.into_values().collect();
    let total_matches = files.iter().map(|f| f.matches_replaced).sum();
    Ok((
        ReplaceBackupManifest {
            id: header.id,
            worktree: header.worktree,
            created_at_ms: header.created_at_ms,
            query_text: header.query_text,
            replacement: header.replacement,
            is_regex: header.is_regex,
            case_sensitive: header.case_sensitive,
            total_matches,
            restored_at_ms: None,
            restored_paths: HashSet::new(),
            files,
        },
        false,
    ))
}

pub fn list_replace_backups(backup_dir: &Path, worktree: &Path) -> Vec<ReplaceBackupManifest> {
    let Ok(canon_wt) = fs::canonicalize(worktree) else { return Vec::new() };
    let Ok(root_fd) = unix_io::open_private_dir(backup_dir, false) else { return Vec::new() };
    let (now_ms, max_age_ms) = (now_unix_ms(), REPLACE_BACKUP_MAX_AGE_SECS * 1000);
    let canon_wt_str = canon_wt.to_string_lossy();
    let mut manifests = Vec::new();
    for name in unix_io::list_dir_names(&root_fd) {
        if !is_tempest_batch_id(&name) {
            continue;
        }
        let Ok(batch_fd) = unix_io::open_private_subdir(&root_fd, &name, false) else { continue };
        let Ok((m, _completed)) =
            load_or_recover_manifest(&batch_fd, &name, MAX_REPLACE_FILE_BYTES)
        else {
            continue;
        };
        if m.worktree == canon_wt_str.as_ref()
            && now_ms.saturating_sub(m.created_at_ms) <= max_age_ms
        {
            manifests.push(m);
        }
    }
    manifests.sort_by(|a, b| b.created_at_ms.cmp(&a.created_at_ms).then_with(|| b.id.cmp(&a.id)));
    manifests
}

#[allow(clippy::too_many_arguments)]
fn undo_one_disk_file(
    file: &ReplaceBackupFile,
    canon_worktree: &Path,
    root_fd: &unix_io::OwnedDirFd,
    batch_fd: &unix_io::OwnedDirFd,
    is_recovered_journal: bool,
    dirty_paths: &HashSet<PathBuf>,
    should_abort_for_editor: Option<&(dyn Fn(&Path) -> bool + Send + Sync)>,
    max_file_bytes: u64,
) -> Result<Option<PathBuf>, SkipReason> {
    let rel_path = PathBuf::from(&file.relative_path);
    if !is_safe_relative_path(&rel_path) || is_protected_vcs_relative(&rel_path) {
        return Err(SkipReason::OutsideWorktree);
    }
    let canon_target = canon_worktree.join(&rel_path);
    if dirty_paths.contains(&canon_target)
        || should_abort_for_editor.is_some_and(|f| f(&canon_target))
    {
        return Err(SkipReason::OpenEditorUnsaved);
    }
    // Walk strictly with O_NOFOLLOW from pinned root_fd so a replaced symlink is refused.
    let (parent_fd, file_c) = unix_io::open_parent_dir_from_root(root_fd, &rel_path)?;
    let (current_bytes, current_stat) =
        unix_io::read_in_parent(&parent_fd, &file_c, max_file_bytes)?;
    let current_sha = sha256_hex(&current_bytes);
    if current_sha != file.after_sha256 {
        // For an interrupted journal entry whose rename never occurred, disk still has original.
        if is_recovered_journal && current_sha == file.original_sha256 {
            return Ok(None);
        }
        return Err(SkipReason::ChangedSinceReplace);
    }
    if file.after_dev != 0
        && (current_stat.dev, current_stat.ino) != (file.after_dev, file.after_ino)
    {
        return Err(SkipReason::ChangedSinceReplace);
    }
    if !is_valid_blob_name(&file.backup_blob) {
        return Err(SkipReason::BackupMissingOrCorrupt);
    }
    let orig_bytes = unix_io::read_private_in_dir(batch_fd, &file.backup_blob, max_file_bytes)
        .map_err(|_| SkipReason::BackupMissingOrCorrupt)?;
    if sha256_hex(&orig_bytes) != file.original_sha256 {
        return Err(SkipReason::BackupMissingOrCorrupt);
    }
    unix_io::verify_root_matches_path(root_fd, canon_worktree)?;
    if should_abort_for_editor.is_some_and(|f| f(&canon_target)) {
        return Err(SkipReason::EditorBecameDirty);
    }
    let base_name = rel_path.file_name().unwrap_or_default().to_string_lossy();
    let abort_check = || should_abort_for_editor.is_some_and(|f| f(&canon_target));
    // Preserve current permissions (`current_stat.mode`) so tightened modes are never broadened!
    unix_io::commit_in_parent_atomic(
        &parent_fd,
        &file_c,
        &base_name,
        &orig_bytes,
        &current_stat,
        &current_sha,
        current_stat.mode,
        max_file_bytes,
        &abort_check,
    )?;
    Ok(Some(canon_target))
}

#[allow(clippy::too_many_arguments)]
pub fn undo_replace_batch(
    backup_dir: &Path,
    batch_id: &str,
    worktree: &Path,
    dirty_paths: &HashSet<PathBuf>,
    should_abort_for_editor: Option<&(dyn Fn(&Path) -> bool + Send + Sync)>,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(ReplaceProgress),
) -> UndoSummary {
    let mut summary = UndoSummary::default();
    let fail = |msg: String| UndoSummary { error: Some(msg), ..Default::default() };
    if !is_tempest_batch_id(batch_id) {
        return fail("Invalid replace backup identifier".into());
    }
    let Some(canon_worktree) = fs::canonicalize(worktree).ok().filter(|p| p.is_dir()) else {
        return fail("Worktree path not found".into());
    };
    let root_fd = match unix_io::open_root_dir(&canon_worktree) {
        Ok(fd) => fd,
        Err(reason) => return fail(reason.to_string()),
    };
    let backup_root_fd = match unix_io::open_private_dir(backup_dir, false) {
        Ok(fd) => fd,
        Err(reason) => return fail(format!("Replace backup directory invalid: {reason}")),
    };
    let batch_fd = match unix_io::open_private_subdir(&backup_root_fd, batch_id, false) {
        Ok(fd) => fd,
        Err(_) => return fail("Replace backup not found".into()),
    };
    if let Err(reason) = unix_io::flock_shared(&batch_fd) {
        return fail(format!("Could not lock replace backup: {reason}"));
    }
    let (mut manifest, was_completed) =
        match load_or_recover_manifest(&batch_fd, batch_id, MAX_REPLACE_FILE_BYTES) {
            Ok(pair) => pair,
            Err(reason) => return fail(format!("Could not read replace backup: {reason}")),
        };
    if manifest.worktree != canon_worktree.to_string_lossy().as_ref() {
        return fail("Replace backup does not belong to this worktree".into());
    }

    let pending: Vec<ReplaceBackupFile> = manifest
        .files
        .iter()
        .filter(|f| !manifest.restored_paths.contains(&f.relative_path))
        .cloned()
        .collect();
    let total_files = pending.len();
    for (idx, file) in pending.iter().enumerate() {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            summary.cancelled = true;
            break;
        }
        on_progress(ReplaceProgress {
            done_files: idx,
            total_files,
            current_file: file.relative_path.clone(),
        });
        match undo_one_disk_file(
            file,
            &canon_worktree,
            &root_fd,
            &batch_fd,
            !was_completed,
            dirty_paths,
            should_abort_for_editor,
            MAX_REPLACE_FILE_BYTES,
        ) {
            Ok(Some(canon)) => {
                manifest.restored_paths.insert(file.relative_path.clone());
                summary.restored_files.push(canon);
            }
            Ok(None) => {
                manifest.restored_paths.insert(file.relative_path.clone());
            }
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

    summary.remaining_disk_files = manifest
        .files
        .iter()
        .filter(|f| !manifest.restored_paths.contains(&f.relative_path))
        .count();
    if summary.remaining_disk_files == 0 {
        manifest.restored_at_ms = Some(now_unix_ms());
    }
    let persist = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| SkipReason::IoError(e.to_string()))
        .and_then(|json| unix_io::write_private_in_dir_atomic(&batch_fd, "manifest.json", &json));
    if let Err(reason) = persist {
        summary.error = Some(format!("Failed to update undo backup status: {reason}"));
    }
    summary
}

/// Prune only positively identified, completed Tempest replace backup batches
/// older than 7 days or beyond [`REPLACE_BACKUP_MAX_COUNT`]. Uses a shared
/// retention lock and non-blocking per-batch locks so active batches are never deleted.
pub fn prune_replace_backups(backup_dir: &Path, keep_id: Option<&str>) {
    let Ok(root_fd) = unix_io::open_private_dir(backup_dir, false) else { return };
    if unix_io::flock_exclusive(&root_fd).is_err() {
        return;
    }
    let (now_ms, max_age_ms) = (now_unix_ms(), REPLACE_BACKUP_MAX_AGE_SECS * 1000);
    let mut completed: Vec<(u64, String)> = Vec::new();
    for name in unix_io::list_dir_names(&root_fd) {
        if !is_tempest_batch_id(&name) {
            continue;
        }
        if keep_id == Some(name.as_str()) {
            completed.push((u64::MAX, name));
            continue;
        }
        let Ok(batch_fd) = unix_io::open_private_subdir(&root_fd, &name, false) else { continue };
        // Skip any batch currently held by an active Replace or Undo.
        if !unix_io::try_flock_exclusive(&batch_fd) {
            continue;
        }
        // Only prune completed Tempest batches (manifest.json present & valid).
        let Ok(bytes) =
            unix_io::read_private_in_dir(&batch_fd, "manifest.json", MAX_REPLACE_FILE_BYTES)
        else {
            continue;
        };
        let Ok(m) = serde_json::from_slice::<ReplaceBackupManifest>(&bytes) else { continue };
        if m.id != name {
            continue;
        }
        if now_ms.saturating_sub(m.created_at_ms) > max_age_ms {
            drop(batch_fd);
            let _ = unix_io::remove_subdir_recursive(&root_fd, &name);
        } else {
            completed.push((m.created_at_ms, name));
        }
    }
    completed.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (_, name) in completed.into_iter().skip(REPLACE_BACKUP_MAX_COUNT) {
        if keep_id != Some(name.as_str())
            && let Ok(batch_fd) = unix_io::open_private_subdir(&root_fd, &name, false)
            && unix_io::try_flock_exclusive(&batch_fd)
        {
            drop(batch_fd);
            let _ = unix_io::remove_subdir_recursive(&root_fd, &name);
        }
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

/// Strictly match Tempest batch IDs: `<13+ decimal digits>-<8 lowercase hex>`.
fn is_tempest_batch_id(id: &str) -> bool {
    let Some((ts, hex)) = id.split_once('-') else { return false };
    ts.len() >= 13
        && ts.len() <= 20
        && ts.bytes().all(|b| b.is_ascii_digit())
        && hex.len() == 8
        && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_valid_blob_name(name: &str) -> bool {
    let Some(num) = name.strip_suffix(".orig") else { return false };
    !num.is_empty() && num.len() <= 10 && num.bytes().all(|b| b.is_ascii_digit())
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
    uid: u32,
    gid: u32,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
}

impl FileIdentity {
    fn same_full_identity(&self, other: &Self) -> bool {
        self.dev == other.dev
            && self.ino == other.ino
            && self.mode == other.mode
            && self.uid == other.uid
            && self.gid == other.gid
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

    pub(super) struct OwnedDirFd(OwnedFd);

    impl OwnedDirFd {
        pub(super) fn raw(&self) -> RawFd {
            self.0.as_raw_fd()
        }
    }

    #[cfg(target_os = "macos")]
    unsafe extern "C" {
        fn renameatx_np(
            fromfd: libc::c_int,
            from: *const libc::c_char,
            tofd: libc::c_int,
            to: *const libc::c_char,
            flags: libc::c_uint,
        ) -> libc::c_int;
        fn acl_get_fd_np(fd: libc::c_int, kind: libc::c_int) -> *mut libc::c_void;
        fn acl_free(obj: *mut libc::c_void) -> libc::c_int;
    }

    #[cfg(target_os = "macos")]
    const RENAME_SWAP: libc::c_uint = 0x0000_0002;
    #[cfg(target_os = "macos")]
    const ACL_TYPE_EXTENDED: libc::c_int = 0x0000_0100;

    fn has_extended_acl(fd: RawFd) -> bool {
        #[cfg(target_os = "macos")]
        unsafe {
            let acl = acl_get_fd_np(fd, ACL_TYPE_EXTENDED);
            if !acl.is_null() {
                let _ = acl_free(acl);
                return true;
            }
            false
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = fd;
            false
        }
    }

    fn cstr(s: &std::ffi::OsStr) -> Result<CString, SkipReason> {
        CString::new(s.as_bytes()).map_err(|_| SkipReason::IoError("path contains NUL byte".into()))
    }

    fn cstr_str(s: &str) -> Result<CString, SkipReason> {
        CString::new(s.as_bytes()).map_err(|_| SkipReason::IoError("name contains NUL byte".into()))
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

    pub(super) fn open_root_dir(canon_worktree: &Path) -> Result<OwnedDirFd, SkipReason> {
        let root_c = cstr(canon_worktree.as_os_str())?;
        let fd = unsafe {
            libc::open(root_c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)
        };
        if fd < 0 {
            return Err(SkipReason::IoError(io::Error::last_os_error().to_string()));
        }
        Ok(OwnedDirFd(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// Verify that `canon_worktree` still resolves to the exact pinned `root_fd`
    /// directory inode so a renamed/rebound checkout root is refused before commit.
    pub(super) fn verify_root_matches_path(
        root_fd: &OwnedDirFd,
        canon_worktree: &Path,
    ) -> Result<(), SkipReason> {
        let mut pinned: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(root_fd.raw(), &mut pinned) } != 0 {
            return Err(SkipReason::FileChangedSinceSearch);
        }
        let root_c = cstr(canon_worktree.as_os_str())?;
        let mut current: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::stat(root_c.as_ptr(), &mut current) } != 0 {
            return Err(SkipReason::FileChangedSinceSearch);
        }
        if pinned.st_dev != current.st_dev || pinned.st_ino != current.st_ino {
            return Err(SkipReason::FileChangedSinceSearch);
        }
        Ok(())
    }

    pub(super) fn flock_shared(dir_fd: &OwnedDirFd) -> Result<(), SkipReason> {
        if unsafe { libc::flock(dir_fd.raw(), libc::LOCK_SH) } != 0 {
            return Err(SkipReason::IoError(io::Error::last_os_error().to_string()));
        }
        Ok(())
    }

    pub(super) fn flock_exclusive(dir_fd: &OwnedDirFd) -> Result<(), SkipReason> {
        if unsafe { libc::flock(dir_fd.raw(), libc::LOCK_EX) } != 0 {
            return Err(SkipReason::IoError(io::Error::last_os_error().to_string()));
        }
        Ok(())
    }

    pub(super) fn try_flock_exclusive(dir_fd: &OwnedDirFd) -> bool {
        unsafe { libc::flock(dir_fd.raw(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
    }

    pub(super) fn list_dir_names(dir_fd: &OwnedDirFd) -> Vec<String> {
        let dup = unsafe { libc::fcntl(dir_fd.raw(), libc::F_DUPFD_CLOEXEC, 0) };
        if dup < 0 {
            return Vec::new();
        }
        let dirp = unsafe { libc::fdopendir(dup) };
        if dirp.is_null() {
            unsafe {
                libc::close(dup);
            }
            return Vec::new();
        }
        let mut names = Vec::new();
        loop {
            let ent = unsafe { libc::readdir(dirp) };
            if ent.is_null() {
                break;
            }
            let d_name = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
            if d_name.to_bytes() == b"." || d_name.to_bytes() == b".." {
                continue;
            }
            if let Ok(s) = d_name.to_str() {
                names.push(s.to_owned());
            }
        }
        unsafe {
            libc::closedir(dirp);
        }
        names
    }

    pub(super) fn open_parent_dir_from_root(
        root_fd: &OwnedDirFd,
        rel_path: &Path,
    ) -> Result<(OwnedDirFd, CString), SkipReason> {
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
        let dup_fd = unsafe { libc::fcntl(root_fd.raw(), libc::F_DUPFD_CLOEXEC, 0) };
        if dup_fd < 0 {
            return Err(SkipReason::IoError(io::Error::last_os_error().to_string()));
        }
        let mut cur_fd = unsafe { OwnedFd::from_raw_fd(dup_fd) };
        for dir in dirs {
            cur_fd = openat_fd(cur_fd.as_raw_fd(), &cstr(dir)?, dir_flags)?;
        }
        Ok((OwnedDirFd(cur_fd), cstr(file_name)?))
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
            uid: st.st_uid,
            gid: st.st_gid,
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

    fn fstatat_identity(dir: RawFd, name: &CString) -> Result<FileIdentity, SkipReason> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatat(dir, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
            return Err(map_open_error(io::Error::last_os_error()));
        }
        stat_to_identity(&st)
    }

    pub(super) fn read_contained_from_root(
        root_fd: &OwnedDirFd,
        rel_path: &Path,
        max_bytes: u64,
    ) -> Result<(Vec<u8>, FileIdentity), SkipReason> {
        let (parent_fd, file_c) = open_parent_dir_from_root(root_fd, rel_path)?;
        read_in_parent(&parent_fd, &file_c, max_bytes)
    }

    pub(super) fn read_in_parent(
        parent_fd: &OwnedDirFd,
        file_c: &CString,
        max_bytes: u64,
    ) -> Result<(Vec<u8>, FileIdentity), SkipReason> {
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        let owned = openat_fd(parent_fd.raw(), file_c, flags)?;
        let id = fstat_identity(owned.as_raw_fd())?;
        if id.size > max_bytes {
            return Err(SkipReason::TooLarge);
        }
        let mut bytes = Vec::with_capacity((id.size as usize).min(1024 * 1024));
        fs::File::from(owned)
            .take(max_bytes + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| SkipReason::IoError(e.to_string()))?;
        if bytes.len() as u64 > max_bytes {
            return Err(SkipReason::TooLarge);
        }
        Ok((bytes, id))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn commit_in_parent_atomic(
        parent_fd: &OwnedDirFd,
        file_c: &CString,
        base_name: &str,
        bytes: &[u8],
        expected: &FileIdentity,
        expected_sha256: &str,
        desired_mode: u32,
        max_bytes: u64,
        should_abort_for_editor: &dyn Fn() -> bool,
    ) -> Result<FileIdentity, SkipReason> {
        // 1. Verify target writability, identity, ownership, and absence of extended ACLs.
        let wr_flags = libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        let check_owned = openat_fd(parent_fd.raw(), file_c, wr_flags)?;
        let cur_id = fstat_identity(check_owned.as_raw_fd())?;
        if has_extended_acl(check_owned.as_raw_fd()) {
            return Err(SkipReason::UnsupportedPermissions("file has an extended ACL".into()));
        }
        drop(check_owned);
        if !cur_id.same_full_identity(expected) {
            return Err(SkipReason::FileChangedSinceSearch);
        }
        let my_uid = unsafe { libc::geteuid() };
        if cur_id.uid != my_uid {
            return Err(SkipReason::UnsupportedPermissions("file owned by another user".into()));
        }

        // 2. Stage new content in a private 0600 temp file inside parent_fd.
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let tmp_flags =
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let (tmp_c, tmp_fd) = loop {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos =
                SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
            let tmp_c = cstr_str(&format!(
                ".{base_name}.tempest-replace.{}.{n}.{nanos}.tmp",
                std::process::id()
            ))?;
            let fd = unsafe {
                libc::openat(parent_fd.raw(), tmp_c.as_ptr(), tmp_flags, 0o600 as libc::c_uint)
            };
            if fd >= 0 {
                break (tmp_c, unsafe { OwnedFd::from_raw_fd(fd) });
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::AlreadyExists || n >= 1000 {
                return Err(map_open_error(err));
            }
        };

        let mut swapped = false;
        let result = (|| -> Result<FileIdentity, SkipReason> {
            let mut tmp_file = fs::File::from(tmp_fd);
            tmp_file.write_all(bytes).map_err(|e| SkipReason::IoError(e.to_string()))?;
            let tmp_raw = tmp_file.as_raw_fd();
            let tmp_stat_pre = fstat_identity(tmp_raw)?;
            if tmp_stat_pre.gid != expected.gid
                && unsafe { libc::fchown(tmp_raw, u32::MAX, expected.gid) } != 0
            {
                return Err(SkipReason::UnsupportedPermissions(
                    "cannot preserve group ownership".into(),
                ));
            }
            if unsafe { libc::fchmod(tmp_raw, desired_mode as libc::mode_t) } != 0 {
                return Err(SkipReason::IoError(io::Error::last_os_error().to_string()));
            }
            tmp_file.sync_all().map_err(|e| SkipReason::IoError(e.to_string()))?;
            let tmp_id = fstat_identity(tmp_raw)?;

            // Verify staging name still refers to our exact prepared FD before swap.
            let name_id = fstatat_identity(parent_fd.raw(), &tmp_c)?;
            if name_id.dev != tmp_id.dev || name_id.ino != tmp_id.ino {
                return Err(SkipReason::FileChangedSinceSearch);
            }
            drop(tmp_file);

            #[cfg(target_os = "macos")]
            {
                // Atomically swap tmp_c and file_c so a concurrent save is never unlinked!
                if unsafe {
                    renameatx_np(
                        parent_fd.raw(),
                        tmp_c.as_ptr(),
                        parent_fd.raw(),
                        file_c.as_ptr(),
                        RENAME_SWAP,
                    )
                } != 0
                {
                    return Err(map_open_error(io::Error::last_os_error()));
                }
                swapped = true;

                // Verify the displaced inode now at tmp_c is STILL the exact original we read.
                let displaced_ok = match read_in_parent(parent_fd, &tmp_c, max_bytes) {
                    Ok((disp_bytes, disp_id)) => {
                        disp_id.same_full_identity(expected)
                            && sha256_hex(&disp_bytes) == expected_sha256
                    }
                    Err(_) => false,
                };
                let target_is_ours = fstatat_identity(parent_fd.raw(), file_c)
                    .is_ok_and(|id| id.dev == tmp_id.dev && id.ino == tmp_id.ino);
                let editor_aborted = should_abort_for_editor();

                if !displaced_ok || !target_is_ours || editor_aborted {
                    // Concurrent save, metadata change, or newly dirty editor! Swap the
                    // displaced file back if file_c still holds our inode; otherwise leave
                    // tmp_c intact to avoid losing data.
                    if target_is_ours {
                        let swapped_back = unsafe {
                            renameatx_np(
                                parent_fd.raw(),
                                tmp_c.as_ptr(),
                                parent_fd.raw(),
                                file_c.as_ptr(),
                                RENAME_SWAP,
                            )
                        } == 0;
                        if swapped_back {
                            unsafe {
                                let _ = libc::unlinkat(parent_fd.raw(), tmp_c.as_ptr(), 0);
                            }
                        }
                    }
                    return Err(if editor_aborted {
                        SkipReason::EditorBecameDirty
                    } else {
                        SkipReason::FileChangedSinceSearch
                    });
                }

                unsafe {
                    let _ = libc::unlinkat(parent_fd.raw(), tmp_c.as_ptr(), 0);
                    let _ = libc::fsync(parent_fd.raw());
                }
                Ok(tmp_id)
            }

            #[cfg(not(target_os = "macos"))]
            {
                let _ = (expected_sha256, max_bytes, &mut swapped);
                if should_abort_for_editor() {
                    return Err(SkipReason::EditorBecameDirty);
                }
                if !fstatat_identity(parent_fd.raw(), file_c)?.same_full_identity(expected) {
                    return Err(SkipReason::FileChangedSinceSearch);
                }
                if unsafe {
                    libc::renameat(
                        parent_fd.raw(),
                        tmp_c.as_ptr(),
                        parent_fd.raw(),
                        file_c.as_ptr(),
                    )
                } != 0
                {
                    return Err(map_open_error(io::Error::last_os_error()));
                }
                unsafe {
                    let _ = libc::fsync(parent_fd.raw());
                }
                Ok(tmp_id)
            }
        })();

        if result.is_err() && !swapped {
            unsafe {
                let _ = libc::unlinkat(parent_fd.raw(), tmp_c.as_ptr(), 0);
            }
        }
        result
    }

    fn verify_private_dir_fd(fd: RawFd, label: &str) -> Result<(), SkipReason> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return Err(SkipReason::IoError(io::Error::last_os_error().to_string()));
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            return Err(SkipReason::IoError(format!("{label} is not a directory")));
        }
        let my_uid = unsafe { libc::geteuid() };
        if st.st_uid != my_uid {
            return Err(SkipReason::UnsupportedPermissions(format!(
                "{label} is not owned by current user"
            )));
        }
        if (st.st_mode & 0o077) != 0 {
            return Err(SkipReason::UnsupportedPermissions(format!(
                "{label} permissions are too open (must be 0700)"
            )));
        }
        Ok(())
    }

    /// Create (with 0700 atomically at creation) and open a private directory
    /// with `O_NOFOLLOW | O_DIRECTORY`, verifying ownership and 0700 mode.
    pub(super) fn open_private_dir(dir: &Path, create: bool) -> Result<OwnedDirFd, SkipReason> {
        if create {
            if let Some(parent) = dir.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent).map_err(|e| SkipReason::IoError(e.to_string()))?;
            }
            let dir_c = cstr(dir.as_os_str())?;
            if unsafe { libc::mkdir(dir_c.as_ptr(), 0o700) } != 0 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::AlreadyExists {
                    return Err(SkipReason::IoError(err.to_string()));
                }
            }
        }
        let dir_c = cstr(dir.as_os_str())?;
        let fd = unsafe {
            libc::open(
                dir_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(map_open_error(io::Error::last_os_error()));
        }
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        verify_private_dir_fd(owned.as_raw_fd(), &dir.display().to_string())?;
        Ok(OwnedDirFd(owned))
    }

    pub(super) fn open_private_subdir(
        parent_fd: &OwnedDirFd,
        name: &str,
        create: bool,
    ) -> Result<OwnedDirFd, SkipReason> {
        let name_c = cstr_str(name)?;
        if create && unsafe { libc::mkdirat(parent_fd.raw(), name_c.as_ptr(), 0o700) } != 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::AlreadyExists {
                return Err(SkipReason::IoError(err.to_string()));
            }
        }
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let owned = openat_fd(parent_fd.raw(), &name_c, flags)?;
        verify_private_dir_fd(owned.as_raw_fd(), name)?;
        Ok(OwnedDirFd(owned))
    }

    pub(super) fn write_private_in_dir(
        dir_fd: &OwnedDirFd,
        name: &str,
        bytes: &[u8],
    ) -> Result<(), SkipReason> {
        let name_c = cstr_str(name)?;
        let flags =
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let fd =
            unsafe { libc::openat(dir_fd.raw(), name_c.as_ptr(), flags, 0o600 as libc::c_uint) };
        if fd < 0 {
            return Err(map_open_error(io::Error::last_os_error()));
        }
        let mut file = fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        file.write_all(bytes).map_err(|e| SkipReason::IoError(e.to_string()))?;
        file.sync_all().map_err(|e| SkipReason::IoError(e.to_string()))?;
        unsafe {
            let _ = libc::fsync(dir_fd.raw());
        }
        Ok(())
    }

    fn verify_private_file_id(id: &FileIdentity, name: &str) -> Result<(), SkipReason> {
        let my_uid = unsafe { libc::geteuid() };
        if id.uid != my_uid {
            return Err(SkipReason::UnsupportedPermissions(format!(
                "backup file {name} is not owned by current user"
            )));
        }
        if (id.mode & 0o077) != 0 {
            return Err(SkipReason::UnsupportedPermissions(format!(
                "backup file {name} permissions are too open (must be 0600)"
            )));
        }
        Ok(())
    }

    pub(super) fn append_private_in_dir(
        dir_fd: &OwnedDirFd,
        name: &str,
        bytes: &[u8],
    ) -> Result<(), SkipReason> {
        let name_c = cstr_str(name)?;
        let flags =
            libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let fd =
            unsafe { libc::openat(dir_fd.raw(), name_c.as_ptr(), flags, 0o600 as libc::c_uint) };
        if fd < 0 {
            return Err(map_open_error(io::Error::last_os_error()));
        }
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        let id = fstat_identity(owned.as_raw_fd())?;
        verify_private_file_id(&id, name)?;
        let mut file = fs::File::from(owned);
        file.write_all(bytes).map_err(|e| SkipReason::IoError(e.to_string()))?;
        file.sync_all().map_err(|e| SkipReason::IoError(e.to_string()))?;
        unsafe {
            let _ = libc::fsync(dir_fd.raw());
        }
        Ok(())
    }

    pub(super) fn write_private_in_dir_atomic(
        dir_fd: &OwnedDirFd,
        name: &str,
        bytes: &[u8],
    ) -> Result<(), SkipReason> {
        let tmp = format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple());
        write_private_in_dir(dir_fd, &tmp, bytes)?;
        let tmp_c = cstr_str(&tmp)?;
        let dst_c = cstr_str(name)?;
        if unsafe { libc::renameat(dir_fd.raw(), tmp_c.as_ptr(), dir_fd.raw(), dst_c.as_ptr()) }
            != 0
        {
            let err = io::Error::last_os_error();
            unsafe {
                let _ = libc::unlinkat(dir_fd.raw(), tmp_c.as_ptr(), 0);
            }
            return Err(map_open_error(err));
        }
        unsafe {
            let _ = libc::fsync(dir_fd.raw());
        }
        Ok(())
    }

    pub(super) fn read_private_in_dir(
        dir_fd: &OwnedDirFd,
        name: &str,
        max_bytes: u64,
    ) -> Result<Vec<u8>, SkipReason> {
        let name_c = cstr_str(name)?;
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        let owned = openat_fd(dir_fd.raw(), &name_c, flags)?;
        let id = fstat_identity(owned.as_raw_fd())?;
        verify_private_file_id(&id, name)?;
        if id.size > max_bytes {
            return Err(SkipReason::TooLarge);
        }
        let mut bytes = Vec::new();
        fs::File::from(owned)
            .take(max_bytes + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| SkipReason::IoError(e.to_string()))?;
        if bytes.len() as u64 > max_bytes {
            return Err(SkipReason::TooLarge);
        }
        Ok(bytes)
    }

    /// Safely delete a pinned batch subdirectory containing only flat files.
    pub(super) fn remove_subdir_recursive(
        parent_fd: &OwnedDirFd,
        name: &str,
    ) -> Result<(), SkipReason> {
        let sub_fd = open_private_subdir(parent_fd, name, false)?;
        let dup = unsafe { libc::fcntl(sub_fd.raw(), libc::F_DUPFD_CLOEXEC, 0) };
        if dup >= 0 {
            let dirp = unsafe { libc::fdopendir(dup) };
            if !dirp.is_null() {
                loop {
                    let ent = unsafe { libc::readdir(dirp) };
                    if ent.is_null() {
                        break;
                    }
                    let d_name = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
                    if d_name.to_bytes() == b"." || d_name.to_bytes() == b".." {
                        continue;
                    }
                    unsafe {
                        let _ = libc::unlinkat(sub_fd.raw(), d_name.as_ptr(), 0);
                    }
                }
                unsafe {
                    libc::closedir(dirp);
                }
            } else {
                unsafe {
                    libc::close(dup);
                }
            }
        }
        drop(sub_fd);
        let name_c = cstr_str(name)?;
        if unsafe { libc::unlinkat(parent_fd.raw(), name_c.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
            return Err(map_open_error(io::Error::last_os_error()));
        }
        Ok(())
    }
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
        FileReplaceTarget {
            file_path: path.to_path_buf(),
            expected_relative_path: None,
            expected_identity: None,
            expected_sha256: sha,
            lines,
        }
    }

    fn run_replace(
        wt: &Path,
        backup_dir: Option<&Path>,
        query: &Query,
        replacement: &str,
        targets: &[FileReplaceTarget],
    ) -> ReplaceSummary {
        let opts = ReplaceOptions {
            worktree: wt,
            query,
            replacement,
            backup_dir,
            cancel: None,
            should_abort_for_editor: None,
            max_file_bytes: MAX_REPLACE_FILE_BYTES,
            before_commit_hook: None,
        };
        apply_replace_with_progress(targets, &opts, &mut |_| {})
    }

    #[test]
    fn preserves_crlf_lf_mixed_no_trailing_newline_and_crlf_anchored_regex() {
        let dir = tempfile::tempdir().unwrap();
        let (crlf, lf, mixed) =
            (dir.path().join("crlf.txt"), dir.path().join("lf.txt"), dir.path().join("mixed.txt"));
        fs::write(&crlf, b"foo one\r\nfoo two").unwrap();
        fs::write(&lf, b"foo one\nfoo two\n").unwrap();
        fs::write(&mixed, b"foo one\r\nfoo two\nfoo three").unwrap();

        let resolver = PathResolver::default();
        if resolver.resolve("rg", None).is_err() {
            return;
        }
        // P2 #14: Anchored regex `one$` must match CRLF disk files through search_with_snapshots!
        let crlf_anchor = search_with_snapshots(
            dir.path(),
            &q("one$", true, true),
            &resolver,
            &HashMap::new(),
            &AtomicBool::new(false),
        );
        assert_eq!(crlf_anchor.files.len(), 3, "anchored regex matches CRLF and LF disk files");

        let query = q("foo", false, true);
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
            .map(|f| FileReplaceTarget {
                file_path: PathBuf::from(&f.file_path),
                expected_relative_path: Some(PathBuf::from(&f.relative_path)),
                expected_identity: f.file_identity,
                expected_sha256: f.sha256.clone(),
                lines: f
                    .lines
                    .iter()
                    .map(|l| {
                        line_t(
                            l.line_number,
                            Some(&l.line_text),
                            &l.submatches.iter().copied().enumerate().collect::<Vec<_>>(),
                        )
                    })
                    .collect(),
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
    fn preserves_utf8_bom_utf16_bom_and_rejects_output_crossing_size_limit() {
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
        assert_eq!(fs::read(&u8_bom).unwrap(), b"\xef\xbb\xbfpin first\r\nsecond pin");
        assert_eq!(
            fs::read(&u16_le).unwrap(),
            encode_text("pin one\r\npin two\r\n", TextEncoding::Utf16Le)
        );
        assert_eq!(fs::read(&u16_be).unwrap(), encode_text("pin alpha\n", TextEncoding::Utf16Be));

        // P1 #10: UTF-16 output crossing max_file_bytes is rejected before commit so Undo can never fail.
        let grow = dir.path().join("grow_utf16.txt");
        let orig_grow = encode_text("a\n", TextEncoding::Utf16Le); // 6 bytes
        fs::write(&grow, &orig_grow).unwrap();
        let query_a = q("a", false, true);
        let opts = ReplaceOptions {
            worktree: dir.path(),
            query: &query_a,
            replacement: "1234567890", // 24 bytes in UTF-16LE
            backup_dir: None,
            cancel: None,
            should_abort_for_editor: None,
            max_file_bytes: 16,
            before_commit_hook: None,
        };
        let res = apply_replace_with_progress(
            &[file_t(&grow, None, vec![line_t(1, Some("a"), &[(0, (0, 1))])])],
            &opts,
            &mut |_| {},
        );
        assert!(res.replaced_files.is_empty());
        assert_eq!(res.skipped_files[0].reason, SkipReason::TooLarge);
        assert_eq!(fs::read(&grow).unwrap(), orig_grow);
    }

    #[test]
    fn skips_non_utf8_utf32_binary_and_changed_files_without_half_rewriting() {
        let dir = tempfile::tempdir().unwrap();
        let (latin1, binary, utf32, changed, stale) = (
            dir.path().join("latin1.txt"),
            dir.path().join("bin.dat"),
            dir.path().join("utf32.txt"),
            dir.path().join("changed.txt"),
            dir.path().join("stale.txt"),
        );
        fs::write(&latin1, b"caf\xe9 needle\n").unwrap();
        fs::write(&binary, b"needle\0\x01\x02\n").unwrap();
        fs::write(&utf32, [0xFF, 0xFE, 0, 0, b'a', 0, 0, 0]).unwrap();
        let orig_hash = sha256_hex(b"needle 1\nneedle 2\n");
        fs::write(&changed, "needle 1\nmutated\n").unwrap();
        fs::write(&stale, "needle 1\nno match\n").unwrap();

        let targets = vec![
            file_t(&latin1, None, vec![line_t(1, None, &[(0, (0, 6))])]),
            file_t(&binary, None, vec![line_t(1, None, &[(0, (0, 6))])]),
            file_t(&utf32, None, vec![line_t(1, None, &[(0, (0, 6))])]),
            file_t(
                &changed,
                Some(orig_hash),
                vec![
                    line_t(1, Some("needle 1"), &[(0, (0, 6))]),
                    line_t(2, Some("needle 2"), &[(0, (0, 6))]),
                ],
            ),
            file_t(
                &stale,
                None,
                vec![line_t(1, None, &[(0, (0, 6))]), line_t(2, None, &[(0, (0, 6))])],
            ),
        ];
        let s = run_replace(dir.path(), None, &q("needle", false, true), "pin", &targets);
        assert!(s.replaced_files.is_empty());
        assert_eq!(
            s.skipped_files.iter().map(|f| &f.reason).collect::<Vec<_>>(),
            vec![
                &SkipReason::UnsupportedEncoding,
                &SkipReason::BinaryFile,
                &SkipReason::UnsupportedEncoding,
                &SkipReason::FileChangedSinceSearch,
                &SkipReason::MatchNoLongerPresent,
            ]
        );
        assert_eq!(fs::read_to_string(&changed).unwrap(), "needle 1\nmutated\n");
        assert_eq!(fs::read_to_string(&stale).unwrap(), "needle 1\nno match\n");
    }

    #[test]
    fn handles_overlapping_zero_width_capture_groups_literal_dollar_and_dense_lines() {
        let dir = tempfile::tempdir().unwrap();
        let (ov, zw, caps) =
            (dir.path().join("ov.txt"), dir.path().join("zw.txt"), dir.path().join("caps.txt"));
        fs::write(&ov, "ababa\n").unwrap();
        fs::write(&zw, "hello\nworld\n").unwrap();
        fs::write(&caps, "user_42 = alice\n").unwrap();

        assert_eq!(
            run_replace(
                dir.path(),
                None,
                &q("aba", true, true),
                "X",
                &[file_t(&ov, None, vec![line_t(1, Some("ababa"), &[(0, (0, 3))])])],
            )
            .total_matches_replaced,
            1
        );
        assert_eq!(fs::read_to_string(&ov).unwrap(), "Xba\n");

        assert_eq!(
            run_replace(
                dir.path(),
                None,
                &q("^", true, true),
                "> ",
                &[file_t(
                    &zw,
                    None,
                    vec![
                        line_t(1, Some("hello"), &[(0, (0, 0))]),
                        line_t(2, Some("world"), &[(0, (0, 0))])
                    ],
                )],
            )
            .total_matches_replaced,
            2
        );
        assert_eq!(fs::read_to_string(&zw).unwrap(), "> hello\n> world\n");

        let q_re = q(r"(?P<prefix>user)_(\d+) = (?P<name>\w+)", true, true);
        run_replace(
            dir.path(),
            None,
            &q_re,
            "${name} ($$id=$2, $1)",
            &[file_t(&caps, None, vec![line_t(1, Some("user_42 = alice"), &[(0, (0, 15))])])],
        );
        assert_eq!(fs::read_to_string(&caps).unwrap(), "alice ($id=42, user)\n");
        run_replace(
            dir.path(),
            None,
            &q("alice", false, true),
            "$1_${name}_$$",
            &[file_t(&caps, None, vec![line_t(1, Some("alice ($id=42, user)"), &[(0, (0, 5))])])],
        );
        assert_eq!(fs::read_to_string(&caps).unwrap(), "$1_${name}_$$ ($id=42, user)\n");

        // P1 #9: Dense matching line (500 hits) is bounded and cropped in preview.
        let dense = "x ".repeat(500);
        let c_x = CompiledQuery::compile(&q("x", false, true)).unwrap();
        let (matches, trunc) = c_x.find_line_matches_bounded(&dense, MAX_MATCHES_PER_LINE);
        assert!(trunc && matches.len() == MAX_MATCHES_PER_LINE);
        let preview = c_x.preview_line(&dense, &[0, 50], 50, "Y").unwrap();
        assert!(preview.before.len() <= MAX_PREVIEW_LINE_BYTES + 10);
        assert!(preview.after.len() <= MAX_PREVIEW_LINE_BYTES + 10);
    }

    #[test]
    fn concurrent_save_interleaving_is_preserved_not_lost() {
        // P1 #3: A concurrent save occurring right before commit is swapped back and reported.
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("race.txt");
        fs::write(&f, "old value\n").unwrap();
        let query = q("old", false, true);
        let hook = |path: &Path| {
            fs::write(path, "concurrent user save!\n").unwrap();
        };
        let opts = ReplaceOptions {
            worktree: dir.path(),
            query: &query,
            replacement: "new",
            backup_dir: None,
            cancel: None,
            should_abort_for_editor: None,
            max_file_bytes: MAX_REPLACE_FILE_BYTES,
            before_commit_hook: Some(&hook),
        };
        let s = apply_replace_with_progress(
            &[file_t(&f, None, vec![line_t(1, Some("old value"), &[(0, (0, 3))])])],
            &opts,
            &mut |_| {},
        );
        assert!(s.replaced_files.is_empty());
        assert_eq!(s.skipped_files[0].reason, SkipReason::FileChangedSinceSearch);
        assert_eq!(fs::read_to_string(&f).unwrap(), "concurrent user save!\n");
    }

    #[test]
    fn symlinks_redirected_identities_and_undo_after_symlink_swap_are_refused() {
        // P1 #4: Escaping symlinks, redirected internal symlinks with identical content, and
        // Undo after a file becomes a symlink to an identical-content sibling are all refused.
        let root = tempfile::tempdir().unwrap();
        let (wt, outside, backups) =
            (root.path().join("wt"), root.path().join("outside"), root.path().join("backups"));
        fs::create_dir_all(&wt).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let secret = outside.join("secret.txt");
        fs::write(&secret, "needle\n").unwrap();
        let escape = wt.join("escape.txt");
        std::os::unix::fs::symlink(&secret, &escape).unwrap();
        let dangling = wt.join("dangling.txt");
        std::os::unix::fs::symlink(wt.join("missing.txt"), &dangling).unwrap();

        let (a, b) = (wt.join("a.txt"), wt.join("b.txt"));
        fs::write(&a, "needle\n").unwrap();
        fs::write(&b, "needle\n").unwrap();
        let alias = wt.join("alias.txt");
        std::os::unix::fs::symlink(&a, &alias).unwrap();

        let resolver = PathResolver::default();
        if resolver.resolve("rg", None).is_err() {
            return;
        }
        let found = search_with_snapshots(
            &wt,
            &q("needle", false, true),
            &resolver,
            &HashMap::new(),
            &AtomicBool::new(false),
        );
        let a_group = found.files.iter().find(|f| f.relative_path == "a.txt").unwrap();

        // Replace `a.txt` with a symlink to identical-content `b.txt` before Replace.
        fs::remove_file(&a).unwrap();
        std::os::unix::fs::symlink(&b, &a).unwrap();
        let redirected = FileReplaceTarget {
            file_path: a.clone(),
            expected_relative_path: Some(PathBuf::from("a.txt")),
            expected_identity: a_group.file_identity,
            expected_sha256: a_group.sha256.clone(),
            lines: vec![line_t(1, Some("needle"), &[(0, (0, 6))])],
        };
        let s1 = run_replace(
            &wt,
            Some(&backups),
            &q("needle", false, true),
            "pin",
            &[
                file_t(&escape, None, vec![line_t(1, None, &[(0, (0, 6))])]),
                file_t(&dangling, None, vec![line_t(1, None, &[(0, (0, 6))])]),
                redirected,
            ],
        );
        assert!(s1.replaced_files.is_empty());
        assert_eq!(s1.skipped_files[0].reason, SkipReason::SymlinkOutsideWorktree);
        assert_eq!(s1.skipped_files[1].reason, SkipReason::DanglingSymlink);
        assert_eq!(fs::read_to_string(&secret).unwrap(), "needle\n");
        assert_eq!(fs::read_to_string(&b).unwrap(), "needle\n");

        // Now restore real `a.txt`, replace it, then swap `a.txt` to a symlink pointing at `b.txt`
        // (with matching after-content "pin\n"): Undo must REFUSE and leave `b.txt` untouched!
        fs::remove_file(&a).unwrap();
        fs::write(&a, "needle\n").unwrap();
        let s2 = run_replace(
            &wt,
            Some(&backups),
            &q("needle", false, true),
            "pin",
            &[file_t(&a, None, vec![line_t(1, Some("needle"), &[(0, (0, 6))])])],
        );
        let batch_id = s2.backup_id.unwrap();
        fs::write(&b, "pin\n").unwrap();
        fs::remove_file(&a).unwrap();
        std::os::unix::fs::symlink(&b, &a).unwrap();
        let undo =
            undo_replace_batch(&backups, &batch_id, &wt, &HashSet::new(), None, None, &mut |_| {});
        assert!(undo.restored_files.is_empty());
        assert_eq!(undo.skipped_files.len(), 1);
        assert_eq!(fs::read_to_string(&b).unwrap(), "pin\n");
    }

    #[test]
    fn permissions_acl_chmod_before_undo_and_insecure_backup_dir_are_enforced() {
        // P1 #5 & #6: Preserve modes, skip restrictive ACLs, preserve tightened chmod on Undo,
        // and reject 0755 / symlinked backup directories.
        let root = tempfile::tempdir().unwrap();
        let (wt, backups) = (root.path().join("wt"), root.path().join("backups"));
        fs::create_dir_all(&wt).unwrap();

        let (script, ro) = (wt.join("run.sh"), wt.join("locked.txt"));
        fs::write(&script, "#!/bin/sh\necho old\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o750)).unwrap();
        fs::write(&ro, "old\n").unwrap();
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o444)).unwrap();

        // Insecure 0755 backup directory is refused (fail closed).
        let bad_backups = root.path().join("bad_backups");
        fs::create_dir_all(&bad_backups).unwrap();
        fs::set_permissions(&bad_backups, fs::Permissions::from_mode(0o755)).unwrap();
        let bad = run_replace(
            &wt,
            Some(&bad_backups),
            &q("old", false, true),
            "new",
            &[file_t(&script, None, vec![line_t(2, Some("echo old"), &[(0, (5, 8))])])],
        );
        assert!(bad.error.is_some() && bad.replaced_files.is_empty());

        // Normal replace preserves 0750 on script, refuses read-only file.
        let s = run_replace(
            &wt,
            Some(&backups),
            &q("old", false, true),
            "new",
            &[
                file_t(&script, None, vec![line_t(2, Some("echo old"), &[(0, (5, 8))])]),
                file_t(&ro, None, vec![line_t(1, Some("old"), &[(0, (0, 3))])]),
            ],
        );
        assert_eq!(s.replaced_files.len(), 1);
        assert_eq!(s.skipped_files[0].reason, SkipReason::ReadOnly);
        assert_eq!(fs::metadata(&script).unwrap().permissions().mode() & 0o777, 0o750);
        let _ = fs::set_permissions(&ro, fs::Permissions::from_mode(0o644));

        // Tighten permissions between Replace and Undo: Undo must keep 0600, NOT broaden to 0750!
        fs::set_permissions(&script, fs::Permissions::from_mode(0o600)).unwrap();
        let batch_id = s.backup_id.unwrap();
        let undo =
            undo_replace_batch(&backups, &batch_id, &wt, &HashSet::new(), None, None, &mut |_| {});
        assert_eq!(undo.restored_files.len(), 1);
        assert_eq!(fs::read_to_string(&script).unwrap(), "#!/bin/sh\necho old\n");
        assert_eq!(fs::metadata(&script).unwrap().permissions().mode() & 0o777, 0o600);

        // macOS restrictive ACL check (when filesystem supports ACLs).
        #[cfg(target_os = "macos")]
        {
            let acl_file = wt.join("acl.txt");
            fs::write(&acl_file, "old acl\n").unwrap();
            let user = std::env::var("USER").unwrap_or_default();
            if !user.is_empty()
                && std::process::Command::new("/bin/chmod")
                    .args(["+a", &format!("user:{user} deny delete"), acl_file.to_str().unwrap()])
                    .status()
                    .is_ok_and(|st| st.success())
            {
                let res = run_replace(
                    &wt,
                    None,
                    &q("old", false, true),
                    "new",
                    &[file_t(&acl_file, None, vec![line_t(1, Some("old acl"), &[(0, (0, 3))])])],
                );
                assert!(res.replaced_files.is_empty());
                assert!(matches!(
                    res.skipped_files[0].reason,
                    SkipReason::UnsupportedPermissions(_)
                ));
                assert_eq!(fs::read_to_string(&acl_file).unwrap(), "old acl\n");
                let _ = std::process::Command::new("/bin/chmod")
                    .args(["-N", acl_file.to_str().unwrap()])
                    .status();
            }
        }
    }

    #[test]
    fn interrupted_journal_recovery_partial_undo_retry_and_safe_pruning() {
        // P1 #1, P2 #12, P2 #17:
        // 1. Delete manifest.json after Replace (simulating crash mid-batch before manifest write):
        //    list_replace_backups and undo_replace_batch still recover via meta.json + journal.jsonl!
        // 2. Partial Undo (one file blocked by dirty editor) keeps remaining file retryable.
        // 3. Pruning never deletes unrelated folders like `manual` or incomplete in-flight batches.
        let root = tempfile::tempdir().unwrap();
        let (wt, backups) = (root.path().join("wt"), root.path().join("backups"));
        fs::create_dir_all(&wt).unwrap();
        let (a, b) = (wt.join("a.txt"), wt.join("b.txt"));
        fs::write(&a, "old a\n").unwrap();
        fs::write(&b, "old b\n").unwrap();

        let s = run_replace(
            &wt,
            Some(&backups),
            &q("old", false, true),
            "new",
            &[
                file_t(&a, None, vec![line_t(1, Some("old a"), &[(0, (0, 3))])]),
                file_t(&b, None, vec![line_t(1, Some("old b"), &[(0, (0, 3))])]),
            ],
        );
        let batch_id = s.backup_id.unwrap();

        // Simulate crash before final manifest write by deleting manifest.json.
        fs::remove_file(backups.join(&batch_id).join("manifest.json")).unwrap();
        let recovered = list_replace_backups(&backups, &wt);
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].id, batch_id);
        assert_eq!(recovered[0].files.len(), 2);

        // First Undo attempt has `b.txt` transiently dirty -> `a.txt` restores, `b.txt` remains!
        let canon_b = fs::canonicalize(&b).unwrap();
        let dirty = HashSet::from([canon_b]);
        let u1 = undo_replace_batch(&backups, &batch_id, &wt, &dirty, None, None, &mut |_| {});
        assert_eq!(
            (u1.restored_files.len(), u1.skipped_files.len(), u1.remaining_disk_files),
            (1, 1, 1)
        );
        assert_eq!(fs::read_to_string(&a).unwrap(), "old a\n");
        assert_eq!(fs::read_to_string(&b).unwrap(), "new b\n");

        // Retry Undo once `b.txt` is clean -> restores `b.txt` cleanly!
        let u2 =
            undo_replace_batch(&backups, &batch_id, &wt, &HashSet::new(), None, None, &mut |_| {});
        assert_eq!(
            (u2.restored_files.len(), u2.skipped_files.len(), u2.remaining_disk_files),
            (1, 0, 0)
        );
        assert_eq!(fs::read_to_string(&b).unwrap(), "old b\n");

        // Unrelated `manual` folder and incomplete in-flight folder survive pruning!
        let manual = backups.join("manual");
        let inflight = backups.join("1700000000000-deadbeef");
        fs::create_dir_all(&manual).unwrap();
        fs::set_permissions(&manual, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(manual.join("keep.txt"), "precious").unwrap();
        fs::create_dir_all(&inflight).unwrap();
        fs::set_permissions(&inflight, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(inflight.join("journal.jsonl"), "").unwrap();

        prune_replace_backups(&backups, None);
        assert!(manual.join("keep.txt").exists(), "unrelated folder never pruned");
        assert!(inflight.join("journal.jsonl").exists(), "in-flight batch never pruned");
    }

    #[test]
    fn fifty_one_matching_lines_propagates_truncation_flag() {
        let resolver = PathResolver::default();
        if resolver.resolve("rg", None).is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let content: String = (1..=55).map(|i| format!("hit line {i}\n")).collect();
        fs::write(dir.path().join("many.txt"), content).unwrap();
        let found = search_with_snapshots(
            dir.path(),
            &q("hit", false, true),
            &resolver,
            &HashMap::new(),
            &AtomicBool::new(false),
        );
        assert!(found.result.truncated, "more than 50 lines in one file sets global truncated");
        assert!(found.files[0].hit_file_limit);
        assert_eq!(found.files[0].lines.len(), MAX_LINES_PER_FILE);
    }

    #[test]
    fn failed_manifest_write_reports_error_and_journal_remains_recoverable() {
        // P1 #1: Inject a failing manifest write (a directory blocking `manifest.json`),
        // verify summary.error is reported, and verify the write-ahead journal still recovers Undo.
        let root = tempfile::tempdir().unwrap();
        let (wt, backups) = (root.path().join("wt"), root.path().join("backups"));
        fs::create_dir_all(&wt).unwrap();
        let f = wt.join("file.txt");
        fs::write(&f, "old value\n").unwrap();

        let backups_clone = backups.clone();
        let hook = |_: &Path| {
            // Find the active batch dir and create a `manifest.json` subdirectory inside it
            // so `renameat(..., "manifest.json")` fails with EISDIR!
            if let Ok(entries) = fs::read_dir(&backups_clone) {
                for ent in entries.flatten() {
                    if ent.path().is_dir() {
                        let _ = fs::create_dir_all(ent.path().join("manifest.json").join("block"));
                    }
                }
            }
        };
        let query = q("old", false, true);
        let opts = ReplaceOptions {
            worktree: &wt,
            query: &query,
            replacement: "new",
            backup_dir: Some(&backups),
            cancel: None,
            should_abort_for_editor: None,
            max_file_bytes: MAX_REPLACE_FILE_BYTES,
            before_commit_hook: Some(&hook),
        };
        let s = apply_replace_with_progress(
            &[file_t(&f, None, vec![line_t(1, Some("old value"), &[(0, (0, 3))])])],
            &opts,
            &mut |_| {},
        );
        assert_eq!(s.replaced_files.len(), 1);
        assert!(s.error.is_some(), "failed manifest write must be reported, never discarded");
        let batch_id = s.backup_id.expect("backup_id preserved even when manifest fails");
        assert_eq!(fs::read_to_string(&f).unwrap(), "new value\n");

        // Remove the injected blocker dir and verify recovery via meta.json + journal.jsonl!
        fs::remove_dir_all(backups.join(&batch_id).join("manifest.json")).unwrap();
        let listed = list_replace_backups(&backups, &wt);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, batch_id);
        let undo =
            undo_replace_batch(&backups, &batch_id, &wt, &HashSet::new(), None, None, &mut |_| {});
        assert_eq!(undo.restored_files.len(), 1);
        assert_eq!(fs::read_to_string(&f).unwrap(), "old value\n");
    }

    #[test]
    fn rebound_checkout_root_mode_change_and_post_skip_blob_numbering() {
        // P1 #3 (rebound root), P1 #5 (mode-only change at commit), and monotonic blob numbering.
        let root = tempfile::tempdir().unwrap();
        let (wt, moved, backups) =
            (root.path().join("wt"), root.path().join("wt-moved"), root.path().join("backups"));
        fs::create_dir_all(&wt).unwrap();
        let (f1, f2) = (wt.join("one.txt"), wt.join("two.txt"));
        fs::write(&f1, "old one\n").unwrap();
        fs::write(&f2, "old two\n").unwrap();
        fs::set_permissions(&f1, fs::Permissions::from_mode(0o644)).unwrap();

        // Mode-only chmod on f1 right before commit must skip f1 (without touching it),
        // AND f2 must still succeed with blob `1.orig` (no EEXIST collision with `0.orig`)!
        let f1_canon = fs::canonicalize(&f1).unwrap();
        let hook = |p: &Path| {
            if p == f1_canon {
                fs::set_permissions(&f1_canon, fs::Permissions::from_mode(0o600)).unwrap();
            }
        };
        let query = q("old", false, true);
        let opts = ReplaceOptions {
            worktree: &wt,
            query: &query,
            replacement: "new",
            backup_dir: Some(&backups),
            cancel: None,
            should_abort_for_editor: None,
            max_file_bytes: MAX_REPLACE_FILE_BYTES,
            before_commit_hook: Some(&hook),
        };
        let s = apply_replace_with_progress(
            &[
                file_t(&f1, None, vec![line_t(1, Some("old one"), &[(0, (0, 3))])]),
                file_t(&f2, None, vec![line_t(1, Some("old two"), &[(0, (0, 3))])]),
            ],
            &opts,
            &mut |_| {},
        );
        assert_eq!(s.skipped_files.len(), 1);
        assert_eq!(s.skipped_files[0].reason, SkipReason::FileChangedSinceSearch);
        assert_eq!(s.replaced_files.len(), 1);
        assert_eq!(fs::read_to_string(&f1).unwrap(), "old one\n");
        assert_eq!(fs::metadata(&f1).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&f2).unwrap(), "new two\n");

        // Rebinding the checkout directory right before commit must refuse the commit!
        let f3 = wt.join("three.txt");
        fs::write(&f3, "old three\n").unwrap();
        let wt_ref = wt.clone();
        let moved_ref = moved.clone();
        let rebind_hook = |_: &Path| {
            fs::rename(&wt_ref, &moved_ref).unwrap();
            fs::create_dir_all(&wt_ref).unwrap();
            fs::write(wt_ref.join("three.txt"), "brand new repo\n").unwrap();
        };
        let opts2 = ReplaceOptions {
            worktree: &wt,
            query: &query,
            replacement: "new",
            backup_dir: None,
            cancel: None,
            should_abort_for_editor: None,
            max_file_bytes: MAX_REPLACE_FILE_BYTES,
            before_commit_hook: Some(&rebind_hook),
        };
        let s2 = apply_replace_with_progress(
            &[file_t(&f3, None, vec![line_t(1, Some("old three"), &[(0, (0, 3))])])],
            &opts2,
            &mut |_| {},
        );
        assert!(s2.replaced_files.is_empty());
        assert_eq!(s2.skipped_files[0].reason, SkipReason::FileChangedSinceSearch);
        assert_eq!(fs::read_to_string(moved.join("three.txt")).unwrap(), "old three\n");
        assert_eq!(fs::read_to_string(wt.join("three.txt")).unwrap(), "brand new repo\n");
    }

    #[test]
    fn huge_minified_line_bounds_stored_bytes_and_still_replaces_accurately() {
        let resolver = PathResolver::default();
        if resolver.resolve("rg", None).is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("bundle.min.js");
        let chunk = format!("{}hit", "x".repeat(300));
        let huge = chunk.repeat(400); // > 120 KiB single line, 400 matches
        fs::write(&f, &huge).unwrap();

        let query = q("hit", false, true);
        let found = search_with_snapshots(
            dir.path(),
            &query,
            &resolver,
            &HashMap::new(),
            &AtomicBool::new(false),
        );
        assert!(found.result.truncated);
        assert_eq!(found.files.len(), 1);
        let line = &found.files[0].lines[0];
        assert!(line.line_truncated, "huge line must be marked truncated");
        assert!(line.line_text.len() <= MAX_PREVIEW_LINE_BYTES + 16);
        assert_eq!(line.submatches.len(), MAX_MATCHES_PER_LINE);
        assert_eq!(line.match_snippets.len(), MAX_MATCHES_PER_LINE);
        assert!(line.match_snippets.iter().all(|(s, _)| s.len() <= MAX_PREVIEW_LINE_BYTES + 16));

        // Applying replace on the first match still replaces accurately using full-line byte offsets.
        let target = FileReplaceTarget {
            file_path: f.clone(),
            expected_relative_path: Some(PathBuf::from("bundle.min.js")),
            expected_identity: found.files[0].file_identity,
            expected_sha256: found.files[0].sha256.clone(),
            lines: vec![LineReplaceTarget {
                line_number: 1,
                expected_line_text: None,
                submatches: vec![(0, line.submatches[0])],
            }],
        };
        let s = run_replace(dir.path(), None, &query, "HIT", &[target]);
        assert_eq!(s.total_matches_replaced, 1);
        let after = fs::read_to_string(&f).unwrap();
        assert!(after.starts_with(&format!("{}HIT", "x".repeat(300))));
    }
}
