//! Replace-across-files engine and durable per-file undo backup store.
//!
//! All I/O runs synchronously here and is called from a background executor.
//! Each file is written via the shared editor save routine
//! ([`crate::files::replace_file`]), so replace-across-files provides the same
//! per-file write guarantees as saving in the editor or running an LSP rename
//! (atomic sibling temp + rename preserving POSIX mode bits; inode identity,
//! macOS xattrs/ACLs, and adversarial sub-millisecond races are out of scope).
//! Before each write, original bytes and a per-file journal record are fsynced
//! to private undo backup storage, and the target file is re-read and compared
//! against the preview snapshot immediately before writing.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::PathResolver;
use crate::files::replace_file;

use super::{MAX_RESULTS, Match, Query, SearchResult, search_with_cancel};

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextEncoding {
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
        f.write_str(match self {
            Self::FileChangedSinceSearch => "changed on disk since search",
            Self::MatchNoLongerPresent => "match no longer present at expected position",
            Self::BinaryFile => "binary file",
            Self::UnsupportedEncoding => "unsupported text encoding (not valid UTF-8/UTF-16)",
            Self::SymlinkOutsideWorktree => "symlink points outside worktree",
            Self::DanglingSymlink => "dangling symlink",
            Self::OutsideWorktree => "path is outside worktree",
            Self::ProtectedVcsPath => "inside .git or .jj metadata",
            Self::NotARegularFile => "not a regular file",
            Self::TooLarge => "file exceeds 20 MB limit",
            Self::ReadOnly => "file is read-only",
            Self::OpenEditorUnsaved => "open in editor with unsaved changes",
            Self::EditorBecameDirty => "edited in an open editor during replace",
            Self::ChangedSinceReplace => "file changed since replace — not overwritten",
            Self::BackupMissingOrCorrupt => "backup snapshot missing or corrupted",
            Self::IoError(msg) => msg.as_str(),
        })
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(64);
    for b in Sha256::digest(bytes) {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn decode_text(bytes: &[u8]) -> Result<(String, TextEncoding), SkipReason> {
    if bytes.starts_with(&[0xFF, 0xFE, 0, 0]) || bytes.starts_with(&[0, 0, 0xFE, 0xFF]) {
        return Err(SkipReason::UnsupportedEncoding);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return if rest.contains(&0) {
            Err(SkipReason::BinaryFile)
        } else {
            std::str::from_utf8(rest)
                .map(|t| (t.to_owned(), TextEncoding::Utf8Bom))
                .map_err(|_| SkipReason::UnsupportedEncoding)
        };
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
    std::str::from_utf8(bytes)
        .map(|t| (t.to_owned(), TextEncoding::Utf8))
        .map_err(|_| SkipReason::UnsupportedEncoding)
}

fn decode_utf16(rest: &[u8], le: bool) -> Result<String, SkipReason> {
    if !rest.len().is_multiple_of(2) {
        return Err(SkipReason::UnsupportedEncoding);
    }
    let units = rest
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&p| if le { u16::from_le_bytes(p) } else { u16::from_be_bytes(p) });
    let mut text = String::with_capacity(rest.len() / 2);
    for ch in char::decode_utf16(units) {
        let ch = ch.map_err(|_| SkipReason::UnsupportedEncoding)?;
        if ch == '\0' {
            return Err(SkipReason::BinaryFile);
        }
        text.push(ch);
    }
    Ok(text)
}

fn encode_text(text: &str, enc: TextEncoding) -> Vec<u8> {
    match enc {
        TextEncoding::Utf8 => text.as_bytes().to_vec(),
        TextEncoding::Utf8Bom => [&[0xEF, 0xBB, 0xBF][..], text.as_bytes()].concat(),
        TextEncoding::Utf16Le | TextEncoding::Utf16Be => {
            let le = enc == TextEncoding::Utf16Le;
            let mut out = Vec::with_capacity(2 + text.len() * 2);
            out.extend_from_slice(if le { &[0xFF, 0xFE] } else { &[0xFE, 0xFF] });
            for u in text.encode_utf16() {
                out.extend_from_slice(&if le { u.to_le_bytes() } else { u.to_be_bytes() });
            }
            out
        }
    }
}

fn split_lines(text: &str) -> Vec<(&str, &str)> {
    let (mut lines, bytes, mut start) = (Vec::new(), text.as_bytes(), 0);
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            let cr = idx > start && bytes[idx - 1] == b'\r';
            lines.push(if cr {
                (&text[start..idx - 1], "\r\n")
            } else {
                (&text[start..idx], "\n")
            });
            start = idx + 1;
        }
    }
    if start < text.len() {
        lines.push((&text[start..], ""));
    }
    lines
}

pub fn crop_snippet(
    line: &str,
    range: (usize, usize),
    max_bytes: usize,
) -> (String, (usize, usize)) {
    let fs = range.0.min(line.len());
    let fe = range.1.min(line.len()).max(fs);
    if line.len() <= max_bytes {
        return (line.to_owned(), (fs, fe));
    }
    let mut ws = fs.saturating_sub(max_bytes.saturating_sub((fe - fs).min(max_bytes)) / 2);
    while ws > 0 && !line.is_char_boundary(ws) {
        ws -= 1;
    }
    let mut we = (ws + max_bytes).min(line.len());
    while we > ws && !line.is_char_boundary(we) {
        we -= 1;
    }
    let mut out = String::with_capacity(we - ws + 6);
    let pfx = if ws > 0 {
        out.push('…');
        '…'.len_utf8()
    } else {
        0
    };
    out.push_str(&line[ws..we]);
    let end = out.len();
    if we < line.len() {
        out.push('…');
    }
    let s = (pfx + fs.saturating_sub(ws)).min(end);
    let e = (pfx + fe.min(we).saturating_sub(ws)).min(end).max(s);
    (out, (s, e))
}

fn push_capped(out: &mut String, s: &str, max_bytes: usize) {
    let rem = max_bytes.saturating_sub(out.len());
    if rem == 0 {
        return;
    }
    if s.len() <= rem {
        out.push_str(s);
    } else {
        let mut end = rem.saturating_sub('…'.len_utf8());
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        out.push_str(&s[..end]);
        out.push('…');
    }
}

fn push_bounded(
    out: &mut String,
    encoded: &mut u64,
    s: &str,
    enc: TextEncoding,
    max_bytes: u64,
) -> Result<(), SkipReason> {
    let add = match enc {
        TextEncoding::Utf8 | TextEncoding::Utf8Bom => s.len() as u64,
        TextEncoding::Utf16Le | TextEncoding::Utf16Be => (s.encode_utf16().count() as u64) * 2,
    };
    let next = encoded.checked_add(add).ok_or(SkipReason::TooLarge)?;
    if next > max_bytes {
        return Err(SkipReason::TooLarge);
    }
    out.push_str(s);
    *encoded = next;
    Ok(())
}

pub type MatchRangePair = ((usize, usize), (usize, usize));

#[derive(Clone, Debug)]
pub struct CompiledQuery {
    regex: Regex,
    is_regex: bool,
}

impl CompiledQuery {
    pub fn compile(query: &Query) -> Result<Self, String> {
        if query.text.is_empty() {
            return Err("Search query is empty".into());
        }
        let pat = if query.is_regex { query.text.clone() } else { regex::escape(&query.text) };
        let regex = RegexBuilder::new(&pat)
            .case_insensitive(!query.case_sensitive)
            .multi_line(false)
            .build()
            .map_err(|err| format!("Invalid regex: {err}"))?;
        Ok(Self { regex, is_regex: query.is_regex })
    }

    fn find_bounded(&self, line: &str, limit: usize) -> (Vec<(usize, usize)>, bool) {
        let mut out = Vec::new();
        for m in self.regex.find_iter(line) {
            if out.len() >= limit {
                return (out, true);
            }
            out.push((m.start(), m.end()));
        }
        (out, false)
    }

    fn expand_match(&self, caps: &regex::Captures<'_>, repl: &str, scratch: &mut String) {
        scratch.clear();
        if self.is_regex {
            caps.expand(repl, scratch);
        } else {
            scratch.push_str(repl);
        }
    }

    pub fn preview_line_all(
        &self,
        line: &str,
        selected: &[usize],
        repl: &str,
        max_matches: usize,
    ) -> (String, Vec<MatchRangePair>) {
        let max_out = line.len().min(MAX_STORED_LINE_BYTES) + MAX_PREVIEW_LINE_BYTES * 4;
        let mut after = String::with_capacity(line.len().min(MAX_PREVIEW_LINE_BYTES * 2));
        let (mut ranges, mut scratch, mut cursor, mut sp) = (Vec::new(), String::new(), 0, 0);
        for (idx, caps) in self.regex.captures_iter(line).take(max_matches).enumerate() {
            let Some(m) = caps.get(0) else { continue };
            push_capped(&mut after, &line[cursor..m.start()], max_out);
            let out_start = after.len();
            while sp < selected.len() && selected[sp] < idx {
                sp += 1;
            }
            if sp < selected.len() && selected[sp] == idx {
                self.expand_match(&caps, repl, &mut scratch);
                let cap = (out_start + MAX_PREVIEW_LINE_BYTES).min(max_out);
                push_capped(&mut after, &scratch, cap);
            } else {
                push_capped(&mut after, m.as_str(), max_out);
            }
            ranges.push(((m.start(), m.end()), (out_start, after.len())));
            cursor = m.end();
        }
        push_capped(&mut after, &line[cursor..], max_out);
        (after, ranges)
    }

    #[allow(clippy::too_many_arguments)]
    fn replace_line_into(
        &self,
        line: &str,
        expected: &[(usize, (usize, usize))],
        repl: &str,
        enc: TextEncoding,
        max_bytes: u64,
        out: &mut String,
        encoded: &mut u64,
    ) -> Result<usize, SkipReason> {
        if expected.is_empty() {
            push_bounded(out, encoded, line, enc, max_bytes)?;
            return Ok(0);
        }
        let mut map = BTreeMap::new();
        for &(idx, r) in expected {
            if map.insert(idx, r).is_some_and(|prev| prev != r) {
                return Err(SkipReason::MatchNoLongerPresent);
            }
        }
        let need = map.keys().next_back().copied().unwrap_or(0) + 1;
        let caps: Vec<_> = self.regex.captures_iter(line).take(need).collect();
        for (&idx, &exp) in &map {
            let m = caps.get(idx).and_then(|c| c.get(0)).ok_or(SkipReason::MatchNoLongerPresent)?;
            if (m.start(), m.end()) != exp {
                return Err(SkipReason::MatchNoLongerPresent);
            }
        }
        let (mut cursor, mut replaced, mut scratch) = (0, 0, String::new());
        for (idx, c) in caps.iter().enumerate() {
            let Some(m) = c.get(0) else { continue };
            push_bounded(out, encoded, &line[cursor..m.start()], enc, max_bytes)?;
            if map.contains_key(&idx) {
                self.expand_match(c, repl, &mut scratch);
                push_bounded(out, encoded, &scratch, enc, max_bytes)?;
                replaced += 1;
            } else {
                push_bounded(out, encoded, m.as_str(), enc, max_bytes)?;
            }
            cursor = m.end();
        }
        push_bounded(out, encoded, &line[cursor..], enc, max_bytes)?;
        Ok(replaced)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchLine {
    pub line_number: u32,
    pub line_text: String,
    pub line_truncated: bool,
    pub submatches: Vec<(usize, usize)>,
}

impl SearchLine {
    fn from_text(line_number: u32, full: &str, mut subs: Vec<(usize, usize)>) -> Self {
        subs.truncate(MAX_MATCHES_PER_LINE);
        let line_truncated = full.len() > MAX_STORED_LINE_BYTES;
        let first = subs.first().copied().unwrap_or((0, 0));
        let line_text = if line_truncated {
            crop_snippet(full, first, MAX_STORED_LINE_BYTES).0
        } else {
            full.to_owned()
        };
        Self { line_number, line_text, line_truncated, submatches: subs }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileSearchGroup {
    pub file_path: String,
    pub canonical_path: Option<PathBuf>,
    pub relative_path: String,
    pub sha256: Option<String>,
    pub is_unsaved_buffer: bool,
    pub skip_reason: Option<SkipReason>,
    pub lines: Vec<SearchLine>,
    pub hit_file_limit: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchWithSnapshots {
    pub result: SearchResult,
    pub files: Vec<FileSearchGroup>,
}

fn scan_lines<'a>(
    items: impl Iterator<Item = (u32, &'a str)>,
    compiled: &CompiledQuery,
    total_lines: &mut usize,
    total_occ: &mut usize,
    truncated: &mut bool,
) -> (Vec<SearchLine>, bool) {
    let (mut lines, mut hit_limit) = (Vec::new(), false);
    for (ln, text) in items {
        let rem = MAX_TOTAL_OCCURRENCES.saturating_sub(*total_occ);
        if rem == 0 || *total_lines >= MAX_RESULTS {
            *truncated = true;
            break;
        }
        let (subs, lt) = compiled.find_bounded(text, MAX_MATCHES_PER_LINE.min(rem));
        if subs.is_empty() {
            continue;
        }
        if lines.len() >= MAX_LINES_PER_FILE {
            hit_limit = true;
            *truncated = true;
            break;
        }
        *truncated |= lt;
        *total_lines += 1;
        *total_occ += subs.len();
        lines.push(SearchLine::from_text(ln, text, subs));
    }
    (lines, hit_limit)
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
    let fail = |e: String| SearchWithSnapshots {
        result: SearchResult { error: Some(e), ..Default::default() },
        files: Vec::new(),
    };
    let compiled = match CompiledQuery::compile(query) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    let Some(canon_wt) = fs::canonicalize(worktree).ok().filter(|p| p.is_dir()) else {
        return fail("Worktree path not found".into());
    };
    let raw = search_with_cancel(worktree, query, resolver, cancel);
    if cancel.load(Ordering::Relaxed) {
        return SearchWithSnapshots::default();
    }
    if raw.error.is_some() {
        return SearchWithSnapshots { result: raw, files: Vec::new() };
    }

    let mut by_file: BTreeMap<String, Vec<Match>> = BTreeMap::new();
    for m in raw.matches {
        by_file.entry(m.file_path.clone()).or_default().push(m);
    }
    let (mut groups, mut seen_canon) = (Vec::new(), HashSet::new());
    let (mut total_lines, mut total_occ, mut truncated) = (0usize, 0usize, raw.truncated);
    let skipped = |file_path, canonical_path, relative_path, sha256, reason, rg: &[Match]| {
        let lines = rg
            .iter()
            .map(|m| SearchLine::from_text(m.line_number, &m.line_text, m.submatches.clone()))
            .collect();
        FileSearchGroup {
            file_path,
            canonical_path,
            relative_path,
            sha256,
            is_unsaved_buffer: false,
            skip_reason: Some(reason),
            lines,
            hit_file_limit: false,
        }
    };

    let mut dirty: Vec<_> = dirty_buffers.iter().collect();
    dirty.sort_by_key(|(a, _)| *a);
    for (dp, text) in dirty {
        if cancel.load(Ordering::Relaxed) {
            return SearchWithSnapshots::default();
        }
        let canon = fs::canonicalize(dp).unwrap_or_else(|_| dp.clone());
        let Ok(rel) = canon.strip_prefix(&canon_wt).map(Path::to_path_buf) else { continue };
        if is_protected_vcs_relative(&rel) {
            continue;
        }
        seen_canon.insert(canon.clone());
        let splits = split_lines(text);
        let iter = splits.iter().enumerate().map(|(i, &(t, _))| ((i + 1) as u32, t));
        let (lines, hit) =
            scan_lines(iter, &compiled, &mut total_lines, &mut total_occ, &mut truncated);
        if !lines.is_empty() {
            groups.push(FileSearchGroup {
                file_path: dp.to_string_lossy().into_owned(),
                canonical_path: Some(canon),
                relative_path: rel.to_string_lossy().into_owned(),
                sha256: Some(sha256_hex(text.as_bytes())),
                is_unsaved_buffer: true,
                skip_reason: None,
                lines,
                hit_file_limit: hit,
            });
        }
    }

    for (file_path, mut rg_lines) in by_file {
        if cancel.load(Ordering::Relaxed) {
            return SearchWithSnapshots::default();
        }
        let hit_rg = rg_lines.len() > MAX_LINES_PER_FILE;
        if hit_rg {
            rg_lines.truncate(MAX_LINES_PER_FILE);
            truncated = true;
        }
        let path = PathBuf::from(&file_path);
        let rel_fb = relative_display(&path, worktree, &canon_wt);
        let (canon, rel_path) = match resolve_contained_path(worktree, &canon_wt, &path) {
            Ok(r) => r,
            Err(r) => {
                groups.push(skipped(file_path, None, rel_fb, None, r, &rg_lines));
                continue;
            }
        };
        if !seen_canon.insert(canon.clone()) {
            continue;
        }
        let rel_str = rel_path.to_string_lossy().into_owned();
        let bytes = match read_regular_file_bounded(&canon, MAX_REPLACE_FILE_BYTES) {
            Ok(b) => b,
            Err(r) => {
                groups.push(skipped(file_path, Some(canon), rel_str, None, r, &rg_lines));
                continue;
            }
        };
        let digest = sha256_hex(&bytes);
        let (decoded, _) = match decode_text(&bytes) {
            Ok(p) => p,
            Err(r) => {
                groups.push(skipped(file_path, Some(canon), rel_str, Some(digest), r, &rg_lines));
                continue;
            }
        };
        let all_lines = split_lines(&decoded);
        let mut seen_ln = HashSet::new();
        let wanted: Vec<_> = rg_lines
            .iter()
            .filter(|l| seen_ln.insert(l.line_number))
            .filter_map(|l| {
                all_lines
                    .get(l.line_number.checked_sub(1)? as usize)
                    .map(|&(t, _)| (l.line_number, t))
            })
            .collect();
        let (lines, hit_s) = scan_lines(
            wanted.into_iter(),
            &compiled,
            &mut total_lines,
            &mut total_occ,
            &mut truncated,
        );
        if !lines.is_empty() {
            groups.push(FileSearchGroup {
                file_path,
                canonical_path: Some(canon),
                relative_path: rel_str,
                sha256: Some(digest),
                is_unsaved_buffer: false,
                skip_reason: None,
                lines,
                hit_file_limit: hit_rg || hit_s,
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
    pub expected_relative_path: Option<PathBuf>,
    pub expected_sha256: Option<String>,
    pub lines: Vec<LineReplaceTarget>,
}

pub struct ReplaceOptions<'a> {
    pub worktree: &'a Path,
    pub query: &'a Query,
    pub replacement: &'a str,
    pub backup_dir: Option<&'a Path>,
    pub cancel: Option<&'a AtomicBool>,
    pub should_abort_for_editor: Option<&'a (dyn Fn(&Path) -> bool + Send + Sync)>,
    pub max_file_bytes: u64,
    #[cfg(test)]
    pub before_write_hook: Option<&'a dyn Fn(&Path)>,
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UndoSummary {
    pub restored_files: Vec<PathBuf>,
    pub skipped_files: Vec<SkippedFile>,
    pub remaining_disk_files: usize,
    pub cancelled: bool,
    pub error: Option<String>,
}

pub fn apply_replace_in_memory(
    text: &str,
    query: &Query,
    repl: &str,
    targets: &[LineReplaceTarget],
    expected_sha256: Option<&str>,
) -> Result<(String, usize), SkipReason> {
    if text.len() as u64 > MAX_REPLACE_FILE_BYTES {
        return Err(SkipReason::TooLarge);
    }
    if expected_sha256.is_some_and(|e| sha256_hex(text.as_bytes()) != e) {
        return Err(SkipReason::FileChangedSinceSearch);
    }
    let compiled = CompiledQuery::compile(query).map_err(SkipReason::IoError)?;
    replace_decoded_bounded(
        text,
        &compiled,
        repl,
        targets,
        TextEncoding::Utf8,
        MAX_REPLACE_FILE_BYTES,
    )
}

fn replace_decoded_bounded(
    text: &str,
    compiled: &CompiledQuery,
    repl: &str,
    targets: &[LineReplaceTarget],
    enc: TextEncoding,
    max_bytes: u64,
) -> Result<(String, usize), SkipReason> {
    type LineEntry<'a> = (Option<&'a str>, Vec<(usize, (usize, usize))>);
    let lines = split_lines(text);
    let mut by_line: BTreeMap<u32, LineEntry<'_>> = BTreeMap::new();
    for t in targets {
        if t.submatches.is_empty() {
            continue;
        }
        let e = by_line
            .entry(t.line_number)
            .or_insert_with(|| (t.expected_line_text.as_deref(), Vec::new()));
        e.0 = e.0.or(t.expected_line_text.as_deref());
        e.1.extend_from_slice(&t.submatches);
    }
    if by_line.is_empty() {
        return Ok((text.to_owned(), 0));
    }
    for (&ln, (exp, _)) in &by_line {
        let &(txt, _) = ln
            .checked_sub(1)
            .and_then(|i| lines.get(i as usize))
            .ok_or(SkipReason::MatchNoLongerPresent)?;
        if exp.is_some_and(|e| txt != e) {
            return Err(SkipReason::FileChangedSinceSearch);
        }
    }
    let mut encoded: u64 = match enc {
        TextEncoding::Utf8 => 0,
        TextEncoding::Utf8Bom => 3,
        TextEncoding::Utf16Le | TextEncoding::Utf16Be => 2,
    };
    if encoded > max_bytes {
        return Err(SkipReason::TooLarge);
    }
    let (mut out, mut total) = (String::with_capacity(text.len().min(max_bytes as usize)), 0);
    for (idx, &(txt, ending)) in lines.iter().enumerate() {
        if let Some((_, subs)) = by_line.get(&((idx + 1) as u32)) {
            total += compiled.replace_line_into(
                txt,
                subs,
                repl,
                enc,
                max_bytes,
                &mut out,
                &mut encoded,
            )?;
        } else {
            push_bounded(&mut out, &mut encoded, txt, enc, max_bytes)?;
        }
        push_bounded(&mut out, &mut encoded, ending, enc, max_bytes)?;
    }
    Ok((out, total))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaceBackupFile {
    pub relative_path: String,
    pub backup_blob: String,
    pub original_sha256: String,
    pub after_sha256: String,
    pub matches_replaced: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaceBackupManifest {
    pub id: String,
    pub worktree: String,
    pub created_at_ms: u64,
    pub query_text: String,
    pub replacement: String,
    #[serde(default)]
    pub total_matches: usize,
    #[serde(default)]
    pub restored_at_ms: Option<u64>,
    #[serde(default)]
    pub restored_paths: HashSet<String>,
    #[serde(default)]
    pub files: Vec<ReplaceBackupFile>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind")]
enum BatchEvent {
    Header { manifest: ReplaceBackupManifest },
    File { file: ReplaceBackupFile },
    Restored { relative_path: String },
    Done { restored_at_ms: u64 },
}

fn append_batch_event(batch_dir: &Path, event: &BatchEvent) -> io::Result<()> {
    let mut line = serde_json::to_vec(event).map_err(io::Error::other)?;
    line.push(b'\n');
    write_private_file(&batch_dir.join("batch.jsonl"), &line, true)
}

fn load_batch(batch_dir: &Path, expected_id: &str) -> Result<ReplaceBackupManifest, String> {
    let bytes = read_private_file(&batch_dir.join("batch.jsonl"), MAX_REPLACE_FILE_BYTES)?
        .ok_or_else(|| "undo batch journal missing".to_owned())?;
    let (mut manifest, mut by_rel) = (None, BTreeMap::new());
    for line in bytes.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        let Ok(ev) = serde_json::from_slice::<BatchEvent>(line) else { continue };
        match ev {
            BatchEvent::Header { manifest: m } => {
                if m.id != expected_id {
                    return Err("undo batch id mismatch".into());
                }
                manifest = Some(m);
            }
            BatchEvent::File { file } => {
                by_rel.insert(file.relative_path.clone(), file);
            }
            BatchEvent::Restored { relative_path } => {
                if let Some(m) = &mut manifest {
                    m.restored_paths.insert(relative_path);
                }
            }
            BatchEvent::Done { restored_at_ms } => {
                if let Some(m) = &mut manifest {
                    m.restored_at_ms = Some(restored_at_ms);
                }
            }
        }
    }
    let mut m = manifest.ok_or_else(|| "undo batch header missing".to_owned())?;
    m.files = by_rel.into_values().collect();
    m.total_matches = m.files.iter().map(|f| f.matches_replaced).sum();
    Ok(m)
}

struct ActiveBackup<'a> {
    batch_dir: PathBuf,
    header_event: &'a BatchEvent,
    started: bool,
    next_blob_idx: usize,
    written_files: usize,
}

impl ActiveBackup<'_> {
    fn save_before_write(
        &mut self,
        file: ReplaceBackupFile,
        orig: &[u8],
    ) -> Result<(), SkipReason> {
        let io_err = |e: io::Error| SkipReason::IoError(e.to_string());
        if !self.started {
            ensure_private_dir(&self.batch_dir, true).map_err(SkipReason::IoError)?;
            append_batch_event(&self.batch_dir, self.header_event).map_err(io_err)?;
            self.started = true;
        }
        write_private_file(&self.batch_dir.join(&file.backup_blob), orig, false).map_err(io_err)?;
        append_batch_event(&self.batch_dir, &BatchEvent::File { file }).map_err(io_err)
    }
}

#[allow(clippy::too_many_arguments)]
fn replace_one_disk_file(
    target: &FileReplaceTarget,
    canon: PathBuf,
    canon_wt: &Path,
    rel_path: &Path,
    rel_str: &str,
    compiled: &CompiledQuery,
    options: &ReplaceOptions<'_>,
    backup: &mut Option<ActiveBackup<'_>>,
) -> Result<Option<ReplacedFile>, SkipReason> {
    let abort = || options.should_abort_for_editor.is_some_and(|f| f(&canon));
    if abort() {
        return Err(SkipReason::EditorBecameDirty);
    }
    let orig = read_regular_file_bounded(&canon, options.max_file_bytes)?;
    let before_sha = sha256_hex(&orig);
    if target.expected_sha256.as_ref().is_some_and(|e| e != &before_sha) {
        return Err(SkipReason::FileChangedSinceSearch);
    }
    let (decoded, enc) = decode_text(&orig)?;
    let (new_text, count) = replace_decoded_bounded(
        &decoded,
        compiled,
        options.replacement,
        &target.lines,
        enc,
        options.max_file_bytes,
    )?;
    if count == 0 {
        return Ok(None);
    }
    let new_bytes = encode_text(&new_text, enc);
    if new_bytes.len() as u64 > options.max_file_bytes {
        return Err(SkipReason::TooLarge);
    }
    let after_sha = sha256_hex(&new_bytes);
    if abort() {
        return Err(SkipReason::EditorBecameDirty);
    }

    if let Some(bk) = backup.as_mut() {
        let blob = format!("{}.orig", bk.next_blob_idx);
        bk.next_blob_idx += 1;
        let rec = ReplaceBackupFile {
            relative_path: rel_str.to_owned(),
            backup_blob: blob,
            original_sha256: before_sha,
            after_sha256: after_sha,
            matches_replaced: count,
        };
        bk.save_before_write(rec, &orig)?;
    }

    #[cfg(test)]
    if let Some(hook) = options.before_write_hook {
        hook(&canon);
    }

    if abort() {
        return Err(SkipReason::EditorBecameDirty);
    }
    let (rc, rr) = resolve_contained_path(options.worktree, canon_wt, &target.file_path)?;
    if rc != canon
        || rr != rel_path
        || read_regular_file_bounded(&canon, options.max_file_bytes)? != orig
    {
        return Err(SkipReason::FileChangedSinceSearch);
    }
    replace_file(&canon, &new_bytes).map_err(map_write_error)?;
    if let Some(bk) = backup.as_mut() {
        bk.written_files += 1;
    }
    Ok(Some(ReplacedFile {
        file_path: target.file_path.clone(),
        canonical_path: canon,
        relative_path: rel_str.to_owned(),
        matches_replaced: count,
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
        Err(err) => return ReplaceSummary { error: Some(err), ..summary },
    };
    let Some(canon_wt) = fs::canonicalize(options.worktree).ok().filter(|p| p.is_dir()) else {
        return ReplaceSummary { error: Some("Worktree path not found".into()), ..summary };
    };
    if let Some(dir) = options.backup_dir
        && let Err(r) = ensure_private_dir(dir, true)
    {
        return ReplaceSummary {
            error: Some(format!("Cannot initialize undo backup directory: {r}")),
            ..summary
        };
    }

    let now_ms = now_unix_ms();
    let batch_id = format!("{now_ms}-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let header = BatchEvent::Header {
        manifest: ReplaceBackupManifest {
            id: batch_id.clone(),
            worktree: canon_wt.to_string_lossy().into_owned(),
            created_at_ms: now_ms,
            query_text: options.query.text.clone(),
            replacement: options.replacement.to_owned(),
            ..Default::default()
        },
    };
    let mut active_backup = options.backup_dir.map(|dir| ActiveBackup {
        batch_dir: dir.join(&batch_id),
        header_event: &header,
        started: false,
        next_blob_idx: 0,
        written_files: 0,
    });

    let total_files = targets.len();
    for (idx, target) in targets.iter().enumerate() {
        if options.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            summary.cancelled = true;
            break;
        }
        let rel_fb = relative_display(&target.file_path, options.worktree, &canon_wt);
        on_progress(ReplaceProgress { done_files: idx, total_files, current_file: rel_fb.clone() });
        let skip = |rel: String, reason: SkipReason| SkippedFile {
            file_path: target.file_path.clone(),
            relative_path: rel,
            reason,
        };
        let (canon, rel_path) =
            match resolve_contained_path(options.worktree, &canon_wt, &target.file_path) {
                Ok(r) => r,
                Err(r) => {
                    summary.skipped_files.push(skip(rel_fb, r));
                    continue;
                }
            };
        if target.expected_relative_path.as_ref().is_some_and(|exp| exp != &rel_path) {
            summary.skipped_files.push(skip(rel_fb, SkipReason::FileChangedSinceSearch));
            continue;
        }
        let rel_str = rel_path.to_string_lossy().into_owned();
        match replace_one_disk_file(
            target,
            canon,
            &canon_wt,
            &rel_path,
            &rel_str,
            &compiled,
            options,
            &mut active_backup,
        ) {
            Ok(Some(rep)) => {
                summary.total_matches_replaced += rep.matches_replaced;
                summary.replaced_files.push(rep);
            }
            Ok(None) => {}
            Err(reason) => summary.skipped_files.push(skip(rel_str, reason)),
        }
    }
    on_progress(ReplaceProgress {
        done_files: total_files,
        total_files,
        current_file: String::new(),
    });

    if let (Some(backup_root), Some(bk)) = (options.backup_dir, active_backup)
        && bk.started
    {
        if bk.written_files == 0 {
            let _ = fs::remove_dir_all(&bk.batch_dir);
        } else {
            summary.backup_id = Some(batch_id.clone());
            prune_replace_backups(backup_root, Some(&batch_id));
        }
    }
    summary
}

pub fn list_replace_backups(backup_dir: &Path, worktree: &Path) -> Vec<ReplaceBackupManifest> {
    if ensure_private_dir(backup_dir, false).is_err() {
        return Vec::new();
    }
    let canon_wt = fs::canonicalize(worktree).unwrap_or_else(|_| worktree.to_path_buf());
    let Ok(entries) = fs::read_dir(backup_dir) else { return Vec::new() };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let bdir = backup_dir.join(&name);
        if is_tempest_batch_id(&name)
            && ensure_private_dir(&bdir, false).is_ok()
            && let Ok(m) = load_batch(&bdir, &name)
            && !m.files.is_empty()
        {
            let m_wt = fs::canonicalize(&m.worktree).unwrap_or_else(|_| PathBuf::from(&m.worktree));
            if m_wt == canon_wt {
                out.push(m);
            }
        }
    }
    out.sort_by(|a, b| b.created_at_ms.cmp(&a.created_at_ms).then_with(|| b.id.cmp(&a.id)));
    out
}

fn undo_one_disk_file(
    file: &ReplaceBackupFile,
    batch_dir: &Path,
    canon_wt: &Path,
    dirty_paths: &HashSet<PathBuf>,
    abort_editor: Option<&(dyn Fn(&Path) -> bool + Send + Sync)>,
) -> Result<Option<PathBuf>, SkipReason> {
    let rel = Path::new(&file.relative_path);
    if !is_safe_relative_path(rel) {
        return Err(SkipReason::OutsideWorktree);
    }
    if is_protected_vcs_relative(rel) {
        return Err(SkipReason::ProtectedVcsPath);
    }
    if !is_valid_blob_name(&file.backup_blob) {
        return Err(SkipReason::BackupMissingOrCorrupt);
    }
    let target_path = canon_wt.join(rel);
    let meta = match fs::symlink_metadata(&target_path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(SkipReason::ChangedSinceReplace);
        }
        Err(e) => return Err(SkipReason::IoError(e.to_string())),
    };
    if meta.file_type().is_symlink() {
        return Err(SkipReason::SymlinkOutsideWorktree);
    }
    if !meta.is_file() {
        return Err(SkipReason::NotARegularFile);
    }
    let canon = fs::canonicalize(&target_path).map_err(|e| SkipReason::IoError(e.to_string()))?;
    if canon != target_path {
        return Err(SkipReason::OutsideWorktree);
    }
    if dirty_paths.contains(&canon) {
        return Err(SkipReason::OpenEditorUnsaved);
    }
    if abort_editor.is_some_and(|f| f(&canon)) {
        return Err(SkipReason::EditorBecameDirty);
    }

    let current = read_regular_file_bounded(&canon, MAX_REPLACE_FILE_BYTES)?;
    let sha = sha256_hex(&current);
    if sha == file.original_sha256 {
        return Ok(None);
    }
    if sha != file.after_sha256 {
        return Err(SkipReason::ChangedSinceReplace);
    }
    let orig = read_private_file(&batch_dir.join(&file.backup_blob), MAX_REPLACE_FILE_BYTES)
        .ok()
        .flatten()
        .filter(|b| sha256_hex(b) == file.original_sha256)
        .ok_or(SkipReason::BackupMissingOrCorrupt)?;
    if abort_editor.is_some_and(|f| f(&canon)) {
        return Err(SkipReason::EditorBecameDirty);
    }
    if read_regular_file_bounded(&canon, MAX_REPLACE_FILE_BYTES)? != current {
        return Err(SkipReason::ChangedSinceReplace);
    }
    replace_file(&canon, &orig).map_err(map_write_error)?;
    Ok(Some(canon))
}

#[allow(clippy::too_many_arguments)]
pub fn undo_replace_batch(
    backup_dir: &Path,
    batch_id: &str,
    worktree: &Path,
    dirty_paths: &HashSet<PathBuf>,
    abort_editor: Option<&(dyn Fn(&Path) -> bool + Send + Sync)>,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(ReplaceProgress),
) -> UndoSummary {
    let fail = |msg: String| UndoSummary { error: Some(msg), ..Default::default() };
    if !is_tempest_batch_id(batch_id) {
        return fail("Invalid replace backup identifier".into());
    }
    let Some(canon_wt) = fs::canonicalize(worktree).ok().filter(|p| p.is_dir()) else {
        return fail("Worktree path not found".into());
    };
    if let Err(r) = ensure_private_dir(backup_dir, false) {
        return fail(format!("Replace backup directory invalid: {r}"));
    }
    let batch_dir = backup_dir.join(batch_id);
    if ensure_private_dir(&batch_dir, false).is_err() {
        return fail("Replace backup not found".into());
    }
    let mut manifest = match load_batch(&batch_dir, batch_id) {
        Ok(m) => m,
        Err(r) => return fail(format!("Could not read replace backup: {r}")),
    };
    let m_wt =
        fs::canonicalize(&manifest.worktree).unwrap_or_else(|_| PathBuf::from(&manifest.worktree));
    if m_wt != canon_wt {
        return fail("Replace backup does not belong to this worktree".into());
    }

    let pending: Vec<_> = manifest
        .files
        .iter()
        .filter(|f| !manifest.restored_paths.contains(&f.relative_path))
        .cloned()
        .collect();
    let (mut summary, total_files) = (UndoSummary::default(), pending.len());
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
        match undo_one_disk_file(file, &batch_dir, &canon_wt, dirty_paths, abort_editor) {
            Ok(restored) => {
                manifest.restored_paths.insert(file.relative_path.clone());
                if let Some(canon) = restored {
                    summary.restored_files.push(canon);
                }
                let ev = BatchEvent::Restored { relative_path: file.relative_path.clone() };
                if let Err(e) = append_batch_event(&batch_dir, &ev) {
                    summary.error = Some(format!("Failed to update undo backup status: {e}"));
                }
            }
            Err(reason) => summary.skipped_files.push(SkippedFile {
                file_path: canon_wt.join(&file.relative_path),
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
    if summary.remaining_disk_files == 0
        && let Err(e) =
            append_batch_event(&batch_dir, &BatchEvent::Done { restored_at_ms: now_unix_ms() })
    {
        summary.error = Some(format!("Failed to update undo backup status: {e}"));
    }
    summary
}

fn prune_replace_backups(backup_dir: &Path, keep_id: Option<&str>) {
    if ensure_private_dir(backup_dir, false).is_err() {
        return;
    }
    let Ok(entries) = fs::read_dir(backup_dir) else { return };
    let (now_ms, max_age_ms) = (now_unix_ms(), REPLACE_BACKUP_MAX_AGE_SECS * 1000);
    let mut kept = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let bdir = backup_dir.join(&name);
        if !is_tempest_batch_id(&name)
            || keep_id == Some(name.as_str())
            || ensure_private_dir(&bdir, false).is_err()
        {
            continue;
        }
        let Ok(m) = load_batch(&bdir, &name) else { continue };
        if now_ms.saturating_sub(m.created_at_ms) > max_age_ms {
            let _ = fs::remove_dir_all(&bdir);
        } else {
            kept.push((m.created_at_ms, name));
        }
    }
    kept.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let keep_n = REPLACE_BACKUP_MAX_COUNT.saturating_sub(usize::from(keep_id.is_some()));
    for (_, name) in kept.into_iter().skip(keep_n) {
        let _ = fs::remove_dir_all(backup_dir.join(&name));
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

fn relative_display(path: &Path, worktree: &Path, canon_wt: &Path) -> String {
    path.strip_prefix(worktree)
        .or_else(|_| path.strip_prefix(canon_wt))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string_lossy().into_owned())
}

fn is_tempest_batch_id(id: &str) -> bool {
    let Some((ts, hex)) = id.split_once('-') else { return false };
    (13..=20).contains(&ts.len())
        && ts.bytes().all(|b| b.is_ascii_digit())
        && hex.len() == 8
        && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_valid_blob_name(name: &str) -> bool {
    name.strip_suffix(".orig")
        .is_some_and(|n| !n.is_empty() && n.len() <= 10 && n.bytes().all(|b| b.is_ascii_digit()))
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

fn resolve_contained_path(
    worktree: &Path,
    canon_wt: &Path,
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
    let Ok(rel) = canon.strip_prefix(canon_wt).map(Path::to_path_buf) else {
        return Err(if is_symlink || has_symlink_inside(worktree, canon_wt, path) {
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

fn has_symlink_inside(worktree: &Path, canon_wt: &Path, path: &Path) -> bool {
    let Some((base, rel)) = path
        .strip_prefix(canon_wt)
        .ok()
        .map(|r| (canon_wt, r))
        .or_else(|| path.strip_prefix(worktree).ok().map(|r| (worktree, r)))
    else {
        return false;
    };
    let mut cur = base.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if fs::symlink_metadata(&cur).is_ok_and(|m| m.file_type().is_symlink()) {
            return true;
        }
    }
    false
}

fn open_and_read_bounded(path: &Path, max_bytes: u64) -> io::Result<Option<Vec<u8>>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    if meta.len() > max_bytes {
        return Ok(None);
    }
    let mut buf = Vec::with_capacity((meta.len().min(max_bytes)) as usize);
    file.take(max_bytes + 1).read_to_end(&mut buf)?;
    Ok((buf.len() as u64 <= max_bytes).then_some(buf))
}

fn read_regular_file_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, SkipReason> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(SkipReason::FileChangedSinceSearch);
        }
        Err(e) => return Err(SkipReason::IoError(e.to_string())),
    };
    if !meta.is_file() {
        return Err(SkipReason::NotARegularFile);
    }
    if meta.len() > max_bytes {
        return Err(SkipReason::TooLarge);
    }
    open_and_read_bounded(path, max_bytes).map_err(map_write_error)?.ok_or(SkipReason::TooLarge)
}

fn map_write_error(err: io::Error) -> SkipReason {
    match err.kind() {
        io::ErrorKind::PermissionDenied => SkipReason::ReadOnly,
        io::ErrorKind::NotFound => SkipReason::FileChangedSinceSearch,
        _ => SkipReason::IoError(err.to_string()),
    }
}

fn ensure_private_dir(dir: &Path, create: bool) -> Result<(), String> {
    if create {
        fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    let meta =
        fs::symlink_metadata(dir).map_err(|e| format!("cannot stat {}: {e}", dir.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!("{} is not a real directory", dir.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        if meta.uid() != unsafe { libc::geteuid() } {
            return Err(format!("{} is not owned by the current user", dir.display()));
        }
        if create {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("cannot chmod {}: {e}", dir.display()))?;
        } else if (meta.mode() & 0o077) != 0 {
            return Err(format!("{} permissions are too open (must be 0700)", dir.display()));
        }
    }
    Ok(())
}

fn write_private_file(path: &Path, bytes: &[u8], append: bool) -> io::Result<()> {
    let mut opts = OpenOptions::new();
    if append {
        opts.create(true).append(true);
    } else {
        opts.write(true).create_new(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut file = opts.open(path)?;
    let res = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if res.is_err() && !append {
        let _ = fs::remove_file(path);
    }
    res?;
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        let dir = fs::File::open(parent)?;
        if let Err(err) = dir.sync_all()
            && !matches!(err.raw_os_error(), Some(libc::EINVAL | libc::ENOTSUP))
        {
            return Err(err);
        }
    }
    Ok(())
}

fn read_private_file(path: &Path, max_bytes: u64) -> Result<Option<Vec<u8>>, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot stat {}: {e}", path.display())),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.uid() != unsafe { libc::geteuid() } || (meta.mode() & 0o077) != 0 {
            return Err(format!("{} failed ownership/permission check", path.display()));
        }
    }
    open_and_read_bounded(path, max_bytes)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?
        .ok_or_else(|| format!("{} exceeds size limit", path.display()))
        .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn q(text: &str, is_regex: bool) -> Query {
        Query { text: text.to_owned(), case_sensitive: true, is_regex }
    }

    fn target_all(path: &Path, rel: &str, query: &Query, bytes: &[u8]) -> FileReplaceTarget {
        let c = CompiledQuery::compile(query).unwrap();
        let (decoded, _) = decode_text(bytes).unwrap();
        let lines = split_lines(&decoded)
            .into_iter()
            .enumerate()
            .filter_map(|(i, (t, _))| {
                let subs: Vec<_> = c.find_bounded(t, 100).0.into_iter().enumerate().collect();
                (!subs.is_empty()).then(|| LineReplaceTarget {
                    line_number: (i + 1) as u32,
                    expected_line_text: Some(t.to_owned()),
                    submatches: subs,
                })
            })
            .collect();
        FileReplaceTarget {
            file_path: path.to_path_buf(),
            expected_relative_path: Some(PathBuf::from(rel)),
            expected_sha256: Some(sha256_hex(bytes)),
            lines,
        }
    }

    fn run_rep(
        wt: &Path,
        query: &Query,
        repl: &str,
        targets: &[FileReplaceTarget],
        bk: Option<&Path>,
    ) -> ReplaceSummary {
        let o = ReplaceOptions {
            worktree: wt,
            query,
            replacement: repl,
            backup_dir: bk,
            cancel: None,
            should_abort_for_editor: None,
            max_file_bytes: MAX_REPLACE_FILE_BYTES,
            before_write_hook: None,
        };
        apply_replace_with_progress(targets, &o, &mut |_| {})
    }

    fn dummy(path: PathBuf) -> FileReplaceTarget {
        let line = LineReplaceTarget {
            line_number: 1,
            expected_line_text: None,
            submatches: vec![(0, (0, 3))],
        };
        FileReplaceTarget {
            file_path: path,
            expected_relative_path: None,
            expected_sha256: None,
            lines: vec![line],
        }
    }

    #[test]
    fn preserves_line_endings_bom_and_skips_binary_or_invalid_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let u8b = |s| encode_text(s, TextEncoding::Utf8Bom);
        let u16l = |s| encode_text(s, TextEncoding::Utf16Le);
        let u16b = |s| encode_text(s, TextEncoding::Utf16Be);
        let cases = [
            ("crlf.txt", b"foo 1\r\nfoo 2".to_vec(), b"bar 1\r\nbar 2".to_vec()),
            ("lf.txt", b"foo a\nfoo b\n".to_vec(), b"bar a\nbar b\n".to_vec()),
            ("u8bom.txt", u8b("foo 1\r\nfoo 2"), u8b("bar 1\r\nbar 2")),
            ("u16le.txt", u16l("foo a\n"), u16l("bar a\n")),
            ("u16be.txt", u16b("foo b"), u16b("bar b")),
        ];
        let query = q("foo", false);
        let mut targets: Vec<_> = cases
            .iter()
            .map(|(n, b, _)| {
                let p = dir.path().join(n);
                fs::write(&p, b).unwrap();
                target_all(&p, n, &query, b)
            })
            .collect();
        let (bad, bin) = (dir.path().join("bad.txt"), dir.path().join("bin.dat"));
        fs::write(&bad, b"foo \xff\xfe\n").unwrap();
        fs::write(&bin, b"foo\0bar\n").unwrap();
        targets.extend([dummy(bad), dummy(bin)]);

        let s = run_rep(dir.path(), &query, "bar", &targets, None);
        assert_eq!(s.replaced_files.len(), 5);
        for (n, _, after) in cases {
            assert_eq!(fs::read(dir.path().join(n)).unwrap(), after);
        }
        assert!(s.skipped_files.iter().any(|x| x.reason == SkipReason::UnsupportedEncoding));
        assert!(s.skipped_files.iter().any(|x| x.reason == SkipReason::BinaryFile));
    }

    #[test]
    fn regex_captures_literal_dollar_zero_width_overlapping_and_budgets() {
        let go = |text: &str, query: &Query, repl: &str, subs: &[(usize, (usize, usize))]| {
            let lt = LineReplaceTarget {
                line_number: 1,
                expected_line_text: Some(text.into()),
                submatches: subs.to_vec(),
            };
            apply_replace_in_memory(text, query, repl, &[lt], None).unwrap().0
        };
        let rq = q(r"(?P<first>[a-z]+)_(\d+)", true);
        assert_eq!(
            go("alpha_12 beta_34", &rq, "$2-${first}-$$-$0", &[(0, (0, 8)), (1, (9, 16))]),
            "12-alpha-$-alpha_12 34-beta-$-beta_34"
        );
        assert_eq!(go("alpha", &q("alpha", false), "$1$$", &[(0, (0, 5))]), "$1$$");
        assert_eq!(go("abc", &q("^", true), "> ", &[(0, (0, 0))]), "> abc");
        assert_eq!(
            CompiledQuery::compile(&q("aa", true)).unwrap().find_bounded("aaa", 10).0,
            vec![(0, 2)]
        );

        let lt = LineReplaceTarget {
            line_number: 1,
            expected_line_text: Some("foo foo foo".into()),
            submatches: vec![(0, (0, 3)), (1, (4, 7)), (2, (8, 11))],
        };
        let c = CompiledQuery::compile(&q("foo", false)).unwrap();
        assert_eq!(
            replace_decoded_bounded(
                "foo foo foo",
                &c,
                &"x".repeat(50),
                &[lt],
                TextEncoding::Utf8,
                64
            ),
            Err(SkipReason::TooLarge)
        );
    }

    #[test]
    fn skips_stale_prewrite_race_readonly_and_preserves_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let (stale, raced, exec, ro) = (
            dir.path().join("stale.txt"),
            dir.path().join("raced.txt"),
            dir.path().join("run.sh"),
            dir.path().join("ro.txt"),
        );
        for (p, t) in
            [(&stale, "foo 1\n"), (&raced, "foo 2\n"), (&exec, "echo foo\n"), (&ro, "foo ro\n")]
        {
            fs::write(p, t).unwrap();
        }
        fs::set_permissions(&exec, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o444)).unwrap();

        let query = q("foo", false);
        let targets = [
            target_all(&stale, "stale.txt", &query, b"foo 1\n"),
            target_all(&raced, "raced.txt", &query, b"foo 2\n"),
            target_all(&exec, "run.sh", &query, b"echo foo\n"),
            target_all(&ro, "ro.txt", &query, b"foo ro\n"),
        ];
        fs::write(&stale, "edited\n").unwrap();
        let rc = fs::canonicalize(&raced).unwrap();
        let hook = |p: &Path| {
            if p == rc {
                fs::write(p, "concurrent\n").unwrap();
            }
        };
        let o = ReplaceOptions {
            worktree: dir.path(),
            query: &query,
            replacement: "bar",
            backup_dir: None,
            cancel: None,
            should_abort_for_editor: None,
            max_file_bytes: MAX_REPLACE_FILE_BYTES,
            before_write_hook: Some(&hook),
        };
        let s = apply_replace_with_progress(&targets, &o, &mut |_| {});
        assert_eq!(s.replaced_files.len(), 1);
        assert_eq!(fs::metadata(&exec).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::read_to_string(&exec).unwrap(), "echo bar\n");
        assert_eq!(fs::read_to_string(&raced).unwrap(), "concurrent\n");
        assert!(s.skipped_files.iter().any(|x| x.reason == SkipReason::ReadOnly));
        let _ = fs::set_permissions(&ro, fs::Permissions::from_mode(0o644));
    }

    #[test]
    fn skips_symlinks_outside_dangling_redirected_and_vcs() {
        let outer = tempfile::tempdir().unwrap();
        let wt = outer.path().join("wt");
        fs::create_dir_all(wt.join(".git")).unwrap();
        let outside = outer.path().join("outside.txt");
        fs::write(&outside, "foo\n").unwrap();
        let (out_link, dangling, git_f) =
            (wt.join("out.txt"), wt.join("dead.txt"), wt.join(".git/config"));
        std::os::unix::fs::symlink(&outside, &out_link).unwrap();
        std::os::unix::fs::symlink(wt.join("missing.txt"), &dangling).unwrap();
        fs::write(&git_f, "foo\n").unwrap();

        let (a, b, link) = (wt.join("a.txt"), wt.join("b.txt"), wt.join("alias.txt"));
        fs::write(&a, "foo\n").unwrap();
        fs::write(&b, "foo\n").unwrap();
        std::os::unix::fs::symlink(&a, &link).unwrap();
        let query = q("foo", false);
        let alias_t = target_all(&link, "a.txt", &query, b"foo\n");
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&b, &link).unwrap();

        let targets =
            [dummy(out_link), dummy(dangling), dummy(outside.clone()), dummy(git_f), alias_t];
        let s = run_rep(&wt, &query, "bar", &targets, None);
        let reasons: Vec<_> = s.skipped_files.iter().map(|x| x.reason.clone()).collect();
        assert_eq!(
            reasons,
            vec![
                SkipReason::SymlinkOutsideWorktree,
                SkipReason::DanglingSymlink,
                SkipReason::OutsideWorktree,
                SkipReason::ProtectedVcsPath,
                SkipReason::FileChangedSinceSearch,
            ]
        );
        assert_eq!(fs::read_to_string(&outside).unwrap(), "foo\n");
        assert_eq!(fs::read_to_string(&b).unwrap(), "foo\n");
    }

    #[test]
    fn undo_chains_refuses_changed_recovers_crash_and_prunes() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, backups) = (dir.path().join("wt"), dir.path().join("backups"));
        fs::create_dir_all(&wt).unwrap();
        let (f1, f2) = (wt.join("one.txt"), wt.join("two.txt"));
        fs::write(&f1, "alpha 1\n").unwrap();
        fs::write(&f2, "alpha 2\n").unwrap();

        let (q1, q2) = (q("alpha", false), q("beta", false));
        let t1 = [
            target_all(&f1, "one.txt", &q1, b"alpha 1\n"),
            target_all(&f2, "two.txt", &q1, b"alpha 2\n"),
        ];
        let b1 = run_rep(&wt, &q1, "beta", &t1, Some(&backups)).backup_id.unwrap();
        let b2 = run_rep(
            &wt,
            &q2,
            "gamma",
            &[target_all(&f1, "one.txt", &q2, b"beta 1\n")],
            Some(&backups),
        )
        .backup_id
        .unwrap();
        let undo = |id: &str, dirty: HashSet<PathBuf>| {
            undo_replace_batch(&backups, id, &wt, &dirty, None, None, &mut |_| {})
        };

        assert!(undo(&b2, HashSet::new()).skipped_files.is_empty());
        assert_eq!(fs::read_to_string(&f1).unwrap(), "beta 1\n");

        let u1a = undo(&b1, HashSet::from([fs::canonicalize(&f2).unwrap()]));
        assert_eq!((u1a.restored_files.len(), u1a.remaining_disk_files), (1, 1));
        fs::write(&f2, "user edit\n").unwrap();
        assert_eq!(
            undo(&b1, HashSet::new()).skipped_files[0].reason,
            SkipReason::ChangedSinceReplace
        );

        fs::write(&f2, "alpha 2\n").unwrap();
        let b3 = run_rep(&wt, &q1, "beta", &t1, Some(&backups)).backup_id.unwrap();
        fs::write(&f2, "alpha 2\n").unwrap(); // simulate crash before f2's rename
        let u3 = undo(&b3, HashSet::new());
        assert_eq!((u3.restored_files.len(), u3.remaining_disk_files), (1, 0));

        let b4 = run_rep(
            &wt,
            &q1,
            "beta",
            &[target_all(&f1, "one.txt", &q1, b"alpha 1\n")],
            Some(&backups),
        )
        .backup_id
        .unwrap();
        let real = wt.join("real.txt");
        fs::write(&real, "beta 1\n").unwrap();
        fs::remove_file(&f1).unwrap();
        std::os::unix::fs::symlink(&real, &f1).unwrap();
        let u4 = undo(&b4, HashSet::new());
        assert!(
            u4.restored_files.is_empty()
                && u4.skipped_files.len() == 1
                && fs::read_to_string(&real).unwrap() == "beta 1\n"
        );

        let foreign = backups.join("keep-me");
        fs::create_dir_all(&foreign).unwrap();
        let (now, wt_s) =
            (now_unix_ms(), fs::canonicalize(&wt).unwrap().to_string_lossy().into_owned());
        let seed = |id: &str, ts: u64| {
            let bd = backups.join(id);
            ensure_private_dir(&bd, true).unwrap();
            let m = ReplaceBackupManifest {
                id: id.into(),
                worktree: wt_s.clone(),
                created_at_ms: ts,
                ..Default::default()
            };
            append_batch_event(&bd, &BatchEvent::Header { manifest: m }).unwrap();
            let bf = ReplaceBackupFile {
                relative_path: "two.txt".into(),
                backup_blob: "0.orig".into(),
                original_sha256: "x".into(),
                after_sha256: "y".into(),
                matches_replaced: 1,
            };
            append_batch_event(&bd, &BatchEvent::File { file: bf }).unwrap();
        };
        let old_ts = now.saturating_sub((REPLACE_BACKUP_MAX_AGE_SECS + 3600) * 1000);
        let old_id = format!("{old_ts}-aaaaaaaa");
        seed(&old_id, old_ts);
        let fresh: Vec<_> = (0..22u64)
            .map(|i| {
                let ts = now - (22 - i) * 1000;
                let id = format!("{ts}-{i:08x}");
                seed(&id, ts);
                id
            })
            .collect();
        prune_replace_backups(&backups, Some(&fresh[0]));
        assert!(
            foreign.exists() && !backups.join(&old_id).exists() && backups.join(&fresh[0]).exists()
        );
        assert_eq!(list_replace_backups(&backups, &wt).len(), REPLACE_BACKUP_MAX_COUNT);

        let sym = dir.path().join("sym_backups");
        std::os::unix::fs::symlink(&backups, &sym).unwrap();
        let t2 = [target_all(&f2, "two.txt", &q1, b"alpha 2\n")];
        assert!(run_rep(&wt, &q1, "x", &t2, Some(&sym)).error.is_some());

        let dirty = HashMap::from([(fs::canonicalize(&f2).unwrap(), "buf_hit\n".to_owned())]);
        assert_eq!(
            search_with_snapshots(
                &wt,
                &q("buf_hit", false),
                &PathResolver::default(),
                &dirty,
                &AtomicBool::new(false)
            )
            .files
            .len(),
            1
        );
        let cancel = AtomicBool::new(true);
        let co = ReplaceOptions {
            worktree: &wt,
            query: &q1,
            replacement: "x",
            backup_dir: None,
            cancel: Some(&cancel),
            should_abort_for_editor: None,
            max_file_bytes: MAX_REPLACE_FILE_BYTES,
            before_write_hook: None,
        };
        assert!(apply_replace_with_progress(&t2, &co, &mut |_| {}).cancelled);
    }
}
