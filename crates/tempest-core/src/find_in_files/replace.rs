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
pub const MAX_TOTAL_CAPTURE_SLOTS: usize = 16_384;
pub const MAX_TOTAL_CAPTURE_BYTES: usize = 1024 * 1024;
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
    ConflictPreserved(String),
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
            Self::ConflictPreserved(path) => {
                write!(f, "concurrent change detected; preserved conflict copy at {path}")
            }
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

/// Hard-cap a long line to a bounded UTF-8 window centered around `range`
/// (strictly `<= max_bytes` of source text even if a single match spans megabytes).
fn crop_snippet_bounds(line: &str, range: (usize, usize), max_bytes: usize) -> (usize, usize) {
    if line.len() <= max_bytes {
        return (0, line.len());
    }
    let focus_start = range.0.min(line.len());
    let focus_end = range.1.min(line.len()).max(focus_start);
    let focus_len = (focus_end - focus_start).min(max_bytes);
    let context = max_bytes.saturating_sub(focus_len) / 2;
    let mut win_start = focus_start.saturating_sub(context);
    while win_start > 0 && !line.is_char_boundary(win_start) {
        win_start -= 1;
    }
    let mut win_end = (win_start + max_bytes).min(line.len());
    while win_end > win_start && !line.is_char_boundary(win_end) {
        win_end -= 1;
    }
    (win_start, win_end)
}

fn crop_snippet(line: &str, range: (usize, usize), max_bytes: usize) -> (String, (usize, usize)) {
    if line.len() <= max_bytes {
        return (line.to_owned(), (range.0.min(line.len()), range.1.min(line.len())));
    }
    let focus_start = range.0.min(line.len());
    let focus_end = range.1.min(line.len()).max(focus_start);
    let (win_start, win_end) = crop_snippet_bounds(line, (focus_start, focus_end), max_bytes);
    let mut out = String::with_capacity(win_end - win_start + 6);
    let prefix = if win_start > 0 {
        out.push('…');
        '…'.len_utf8()
    } else {
        0
    };
    out.push_str(&line[win_start..win_end]);
    let content_end = out.len();
    if win_end < line.len() {
        out.push('…');
    }
    let adj_start = (prefix + focus_start.saturating_sub(win_start)).min(content_end);
    let adj_end =
        (prefix + focus_end.min(win_end).saturating_sub(win_start)).min(content_end).max(adj_start);
    (out, (adj_start, adj_end))
}

fn encoded_chunk_len(s: &str, encoding: TextEncoding) -> u64 {
    match encoding {
        TextEncoding::Utf8 | TextEncoding::Utf8Bom => s.len() as u64,
        TextEncoding::Utf16Le | TextEncoding::Utf16Be => (s.encode_utf16().count() as u64) * 2,
    }
}

fn encoding_bom_len(encoding: TextEncoding) -> u64 {
    match encoding {
        TextEncoding::Utf8 => 0,
        TextEncoding::Utf8Bom => 3,
        TextEncoding::Utf16Le | TextEncoding::Utf16Be => 2,
    }
}

/// Checked output sink that tracks encoded byte length incrementally and returns
/// `SkipReason::TooLarge` BEFORE allocating past `max_encoded_bytes`.
struct BoundedTextSink {
    out: String,
    encoded_bytes: u64,
    max_encoded_bytes: u64,
    encoding: TextEncoding,
}

impl BoundedTextSink {
    fn new(
        initial_cap: usize,
        encoding: TextEncoding,
        max_encoded_bytes: u64,
    ) -> Result<Self, SkipReason> {
        let bom = encoding_bom_len(encoding);
        if bom > max_encoded_bytes {
            return Err(SkipReason::TooLarge);
        }
        Ok(Self {
            out: String::with_capacity(initial_cap.min(max_encoded_bytes as usize)),
            encoded_bytes: bom,
            max_encoded_bytes,
            encoding,
        })
    }

    fn push_str(&mut self, s: &str) -> Result<(), SkipReason> {
        let add = encoded_chunk_len(s, self.encoding);
        let next = self.encoded_bytes.checked_add(add).ok_or(SkipReason::TooLarge)?;
        if next > self.max_encoded_bytes {
            return Err(SkipReason::TooLarge);
        }
        self.out.push_str(s);
        self.encoded_bytes = next;
        Ok(())
    }

    fn into_string(self) -> String {
        self.out
    }
}

fn push_str_capped_preview(out: &mut String, s: &str, max_bytes: usize) -> bool {
    let remaining = max_bytes.saturating_sub(out.len());
    if remaining == 0 {
        return false;
    }
    if s.len() <= remaining {
        out.push_str(s);
        out.len() < max_bytes
    } else {
        let mut end = remaining.saturating_sub('…'.len_utf8());
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        out.push_str(&s[..end]);
        out.push('…');
        false
    }
}

#[derive(Clone, Debug)]
enum ReplacementToken {
    Literal(std::ops::Range<usize>),
    LiteralDollar,
    Group(usize),
}

/// Pre-parsed replacement template parsed in guaranteed O(N) time (never scans
/// suffixes quadratically on malformed `${` sequences) and reusable across rows (P1 #5).
#[derive(Clone, Debug)]
pub struct ParsedReplacement {
    source: String,
    tokens: Vec<ReplacementToken>,
}

impl ParsedReplacement {
    pub fn parse(regex: &Regex, is_regex: bool, replacement: &str) -> Self {
        let source = replacement.to_owned();
        if !is_regex {
            let tokens = if replacement.is_empty() {
                Vec::new()
            } else {
                vec![ReplacementToken::Literal(0..replacement.len())]
            };
            return Self { source, tokens };
        }
        let mut named: HashMap<&str, usize> = HashMap::new();
        for (idx, name) in regex.capture_names().enumerate() {
            if let Some(n) = name {
                named.insert(n, idx);
            }
        }
        let lookup = |key: &str| key.parse::<usize>().ok().or_else(|| named.get(key).copied());
        let bytes = replacement.as_bytes();
        let mut tokens = Vec::new();
        let mut i = 0usize;
        let mut literal_start = 0usize;
        // Monotonically advancing `}` pointer guarantees strict O(N) even for `"${".repeat(100_000)`.
        let mut next_close = bytes.iter().position(|&b| b == b'}');
        while i < bytes.len() {
            if bytes[i] != b'$' {
                i += 1;
                continue;
            }
            if i > literal_start {
                tokens.push(ReplacementToken::Literal(literal_start..i));
            }
            if i + 1 >= bytes.len() {
                tokens.push(ReplacementToken::LiteralDollar);
                return Self { source, tokens };
            }
            match bytes[i + 1] {
                b'$' => {
                    tokens.push(ReplacementToken::LiteralDollar);
                    i += 2;
                    literal_start = i;
                }
                b'{' => {
                    while let Some(pos) = next_close
                        && pos < i + 2
                    {
                        next_close =
                            bytes[pos + 1..].iter().position(|&b| b == b'}').map(|r| pos + 1 + r);
                    }
                    if let Some(close_pos) = next_close {
                        let key = &replacement[i + 2..close_pos];
                        if let Some(idx) = lookup(key) {
                            tokens.push(ReplacementToken::Group(idx));
                        }
                        i = close_pos + 1;
                        literal_start = i;
                    } else {
                        tokens.push(ReplacementToken::LiteralDollar);
                        i += 1;
                        literal_start = i;
                    }
                }
                b if b.is_ascii_alphanumeric() || b == b'_' => {
                    let start = i + 1;
                    let mut end = start;
                    while end < bytes.len()
                        && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                    {
                        end += 1;
                    }
                    if let Some(idx) = lookup(&replacement[start..end]) {
                        tokens.push(ReplacementToken::Group(idx));
                    }
                    i = end;
                    literal_start = i;
                }
                _ => {
                    tokens.push(ReplacementToken::LiteralDollar);
                    i += 1;
                    literal_start = i;
                }
            }
        }
        if literal_start < replacement.len() {
            tokens.push(ReplacementToken::Literal(literal_start..replacement.len()));
        }
        Self { source, tokens }
    }

    fn expand<'a, E>(
        &'a self,
        mut get_group: impl FnMut(usize) -> Option<&'a str>,
        mut emit: impl FnMut(&str) -> Result<(), E>,
    ) -> Result<(), E> {
        for tok in &self.tokens {
            match tok {
                ReplacementToken::Literal(r) => emit(&self.source[r.clone()])?,
                ReplacementToken::LiteralDollar => emit("$")?,
                ReplacementToken::Group(idx) => {
                    if let Some(text) = get_group(*idx) {
                        emit(text)?;
                    }
                }
            }
        }
        Ok(())
    }
}

/// One match indexed inside a cropped display window for a line exceeding `MAX_STORED_LINE_BYTES`.
/// Capture strings live once per original match on [`SearchLine::match_groups`] (P1 #4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowMatch {
    pub submatch_idx: usize,
    pub local_range: (usize, usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CroppedMatchWindow {
    pub window_text: String,
    pub focus_pos: usize,
    pub matches: Vec<WindowMatch>,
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

    pub fn parse_replacement(&self, replacement: &str) -> ParsedReplacement {
        ParsedReplacement::parse(&self.regex, self.is_regex, replacement)
    }

    fn expand_parsed_capped_preview(
        parsed: &ParsedReplacement,
        caps: &regex::Captures<'_>,
        out: &mut String,
        max_out_bytes: usize,
    ) {
        let _ = parsed.expand::<()>(
            |idx| caps.get(idx).map(|m| m.as_str()),
            |piece| {
                if push_str_capped_preview(out, piece, max_out_bytes) { Ok(()) } else { Err(()) }
            },
        );
    }

    /// Compute a bounded after-line and every match's `(before_range, after_range)` in
    /// one linear pass over `line` using sorted `selected_sorted` indices.
    pub fn preview_line_all(
        &self,
        line: &str,
        selected_sorted: &[usize],
        replacement: &str,
        max_matches: usize,
    ) -> (String, Vec<MatchRangePair>) {
        let parsed = self.parse_replacement(replacement);
        self.preview_line_all_parsed(line, selected_sorted, &parsed, max_matches)
    }

    pub fn preview_line_all_parsed(
        &self,
        line: &str,
        selected_sorted: &[usize],
        parsed: &ParsedReplacement,
        max_matches: usize,
    ) -> (String, Vec<MatchRangePair>) {
        let max_out = line.len().min(MAX_STORED_LINE_BYTES) + MAX_PREVIEW_LINE_BYTES * 4;
        let mut after = String::with_capacity(line.len().min(MAX_PREVIEW_LINE_BYTES * 2));
        let mut ranges = Vec::new();
        let (mut cursor, mut sel_pos) = (0usize, 0usize);
        for (idx, caps) in self.regex.captures_iter(line).take(max_matches).enumerate() {
            let Some(m) = caps.get(0) else { continue };
            let _ = push_str_capped_preview(&mut after, &line[cursor..m.start()], max_out);
            let out_start = after.len();
            while sel_pos < selected_sorted.len() && selected_sorted[sel_pos] < idx {
                sel_pos += 1;
            }
            if sel_pos < selected_sorted.len() && selected_sorted[sel_pos] == idx {
                let cap_here = (out_start + MAX_PREVIEW_LINE_BYTES).min(max_out);
                Self::expand_parsed_capped_preview(parsed, &caps, &mut after, cap_here);
            } else {
                let _ = push_str_capped_preview(&mut after, m.as_str(), max_out);
            }
            ranges.push(((m.start(), m.end()), (out_start, after.len())));
            cursor = m.end();
        }
        let _ = push_str_capped_preview(&mut after, &line[cursor..], max_out);
        (after, ranges)
    }

    /// Preview a pre-cropped long-line window using the original line's captured
    /// groups (stored once per match on `match_groups`) and including neighboring
    /// selected matches inside the window (P1 #4, P1 #5, P2 #11).
    pub fn preview_cropped_window(
        &self,
        window: &CroppedMatchWindow,
        match_groups: &[Vec<Option<String>>],
        is_selected: impl Fn(usize) -> bool,
        parsed: &ParsedReplacement,
    ) -> LinePreview {
        let max_out = MAX_PREVIEW_LINE_BYTES * 3;
        let mut after = String::with_capacity(window.window_text.len().min(max_out));
        let mut cursor = 0usize;
        let mut focus_before = (0usize, 0usize);
        let mut focus_after = (0usize, 0usize);
        for (pos, wm) in window.matches.iter().enumerate() {
            let s = wm.local_range.0.min(window.window_text.len()).max(cursor);
            let e = wm.local_range.1.min(window.window_text.len()).max(s);
            let _ = push_str_capped_preview(&mut after, &window.window_text[cursor..s], max_out);
            let out_start = after.len();
            if is_selected(wm.submatch_idx) {
                let cap_here = (out_start + MAX_PREVIEW_LINE_BYTES).min(max_out);
                let groups = match_groups.get(wm.submatch_idx).map(Vec::as_slice).unwrap_or(&[]);
                let _ = parsed.expand::<()>(
                    |idx| groups.get(idx).and_then(|g| g.as_deref()),
                    |piece| {
                        if push_str_capped_preview(&mut after, piece, cap_here) {
                            Ok(())
                        } else {
                            Err(())
                        }
                    },
                );
            } else {
                let _ = push_str_capped_preview(&mut after, &window.window_text[s..e], max_out);
            }
            let out_end = after.len();
            if pos == window.focus_pos {
                focus_before = (s, e);
                focus_after = (out_start, out_end);
            }
            cursor = e;
        }
        let _ = push_str_capped_preview(&mut after, &window.window_text[cursor..], max_out);
        LinePreview {
            before: window.window_text.clone(),
            after,
            before_range: focus_before,
            after_range: focus_after,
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
        let mut sink =
            BoundedTextSink::new(line.len(), TextEncoding::Utf8, MAX_REPLACE_FILE_BYTES)?;
        let count = self.replace_line_selected_into(line, expected, replacement, &mut sink)?;
        Ok((sink.into_string(), count))
    }

    fn replace_line_selected_into(
        &self,
        line: &str,
        expected: &[(usize, (usize, usize))],
        replacement: &str,
        sink: &mut BoundedTextSink,
    ) -> Result<usize, SkipReason> {
        if expected.is_empty() {
            sink.push_str(line)?;
            return Ok(0);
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
        let parsed = self.parse_replacement(replacement);
        let (mut cursor, mut replaced) = (0usize, 0usize);
        for (idx, caps) in captures.iter().enumerate() {
            let Some(m) = caps.get(0) else { continue };
            sink.push_str(&line[cursor..m.start()])?;
            if target_map.contains_key(&idx) {
                parsed
                    .expand(|gi| caps.get(gi).map(|g| g.as_str()), |piece| sink.push_str(piece))?;
                replaced += 1;
            } else {
                sink.push_str(m.as_str())?;
            }
            cursor = m.end();
        }
        sink.push_str(&line[cursor..])?;
        Ok(replaced)
    }
}

fn cap_group_str(s: &str) -> String {
    if s.len() <= MAX_PREVIEW_LINE_BYTES {
        return s.to_owned();
    }
    let mut end = MAX_PREVIEW_LINE_BYTES;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

struct CaptureBudget {
    remaining_slots: usize,
    remaining_bytes: usize,
}

impl Default for CaptureBudget {
    fn default() -> Self {
        Self { remaining_slots: MAX_TOTAL_CAPTURE_SLOTS, remaining_bytes: MAX_TOTAL_CAPTURE_BYTES }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchLine {
    pub line_number: u32,
    pub line_text: String,
    pub line_truncated: bool,
    pub cropped_windows: Vec<CroppedMatchWindow>,
    /// Original-line capture groups stored ONCE per match (indexed by `submatch_idx`),
    /// bounded by `MAX_TOTAL_CAPTURE_SLOTS` and `MAX_TOTAL_CAPTURE_BYTES` (P1 #4).
    pub match_groups: Vec<Vec<Option<String>>>,
    pub submatches: Vec<(usize, usize)>,
}

impl SearchLine {
    fn from_rg_fallback(
        line_number: u32,
        line_text: &str,
        mut submatches: Vec<(usize, usize)>,
    ) -> Self {
        submatches.truncate(MAX_MATCHES_PER_LINE);
        let (cropped_text, _) = crop_snippet(
            line_text,
            submatches.first().copied().unwrap_or((0, 0)),
            MAX_STORED_LINE_BYTES,
        );
        Self {
            line_number,
            line_text: cropped_text,
            line_truncated: line_text.len() > MAX_STORED_LINE_BYTES,
            cropped_windows: Vec::new(),
            match_groups: Vec::new(),
            submatches,
        }
    }

    fn from_source_line(
        line_number: u32,
        full_line: &str,
        compiled: &CompiledQuery,
        limit: usize,
        budget: &mut CaptureBudget,
    ) -> (Self, bool) {
        if full_line.len() <= MAX_STORED_LINE_BYTES {
            let (subs, trunc) = compiled.find_line_matches_bounded(full_line, limit);
            return (
                Self {
                    line_number,
                    line_text: full_line.to_owned(),
                    line_truncated: false,
                    cropped_windows: Vec::new(),
                    match_groups: Vec::new(),
                    submatches: subs,
                },
                trunc,
            );
        }
        // Long line (> 4 KiB): store capture groups ONCE per match under a global slot/byte
        // budget and reference them by `submatch_idx` from cropped windows (P1 #4, P2 #11).
        let mut submatches = Vec::new();
        let mut match_groups: Vec<Vec<Option<String>>> = Vec::new();
        let mut trunc = false;
        for caps in compiled.regex.captures_iter(full_line) {
            if submatches.len() >= limit {
                trunc = true;
                break;
            }
            let Some(m) = caps.get(0) else { continue };
            submatches.push((m.start(), m.end()));
            let slots = caps.len();
            if slots <= budget.remaining_slots && budget.remaining_bytes > 0 {
                budget.remaining_slots -= slots;
                let mut groups = Vec::with_capacity(slots);
                for gi in 0..slots {
                    if let Some(g) = caps.get(gi)
                        && budget.remaining_bytes > 0
                    {
                        let capped = cap_group_str(g.as_str());
                        if capped.len() <= budget.remaining_bytes {
                            budget.remaining_bytes -= capped.len();
                            groups.push(Some(capped));
                        } else {
                            budget.remaining_bytes = 0;
                            groups.push(None);
                        }
                    } else {
                        groups.push(None);
                    }
                }
                match_groups.push(groups);
            } else {
                match_groups.push(Vec::new());
            }
        }
        if submatches.is_empty() {
            return (
                Self {
                    line_number,
                    line_text: String::new(),
                    line_truncated: true,
                    cropped_windows: Vec::new(),
                    match_groups: Vec::new(),
                    submatches,
                },
                false,
            );
        }
        let (first_crop, _) = crop_snippet(full_line, submatches[0], MAX_PREVIEW_LINE_BYTES);
        let mut cropped_windows = Vec::with_capacity(submatches.len());
        for (idx, &range) in submatches.iter().enumerate() {
            let (win_start, win_end) =
                crop_snippet_bounds(full_line, range, MAX_PREVIEW_LINE_BYTES);
            let mut window_text = String::with_capacity(win_end - win_start + 6);
            let prefix = if win_start > 0 {
                window_text.push('…');
                '…'.len_utf8()
            } else {
                0
            };
            window_text.push_str(&full_line[win_start..win_end]);
            let content_end = window_text.len();
            if win_end < full_line.len() {
                window_text.push('…');
            }
            let mut win_matches = Vec::new();
            let mut focus_pos = 0usize;
            for (other_idx, &(os, oe)) in submatches.iter().enumerate() {
                if oe < win_start || os > win_end {
                    continue;
                }
                let ls = (prefix + os.saturating_sub(win_start)).min(content_end);
                let le =
                    (prefix + oe.min(win_end).saturating_sub(win_start)).min(content_end).max(ls);
                if other_idx == idx {
                    focus_pos = win_matches.len();
                }
                win_matches.push(WindowMatch { submatch_idx: other_idx, local_range: (ls, le) });
            }
            cropped_windows.push(CroppedMatchWindow {
                window_text,
                focus_pos,
                matches: win_matches,
            });
        }
        (
            Self {
                line_number,
                line_text: first_crop,
                line_truncated: true,
                cropped_windows,
                match_groups,
                submatches,
            },
            trunc,
        )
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

    // Group rg's matches by file with bounded fallback lines for plain Find on skipped files.
    let mut by_file: BTreeMap<String, Vec<SearchLine>> = BTreeMap::new();
    let mut fallback_occ = 0usize;
    let mut truncated = raw.truncated;
    for m in &raw.matches {
        let entry = by_file.entry(m.file_path.clone()).or_default();
        if entry.len() > MAX_LINES_PER_FILE {
            truncated = true;
            continue;
        }
        let rem = MAX_TOTAL_OCCURRENCES.saturating_sub(fallback_occ);
        let subs = if rem == 0 {
            truncated = true;
            Vec::new()
        } else {
            let mut s = m.submatches.clone();
            if s.len() > rem {
                s.truncate(rem);
                truncated = true;
            }
            fallback_occ += s.len().max(1);
            s
        };
        entry.push(SearchLine::from_rg_fallback(m.line_number, &m.line_text, subs));
    }

    let (mut groups, mut seen_canon) = (Vec::new(), HashSet::new());
    let (mut total_lines, mut total_occurrences) = (0usize, 0usize);
    let mut capture_budget = CaptureBudget::default();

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
            let (line, line_trunc) = SearchLine::from_source_line(
                (idx + 1) as u32,
                split.text,
                &compiled,
                MAX_MATCHES_PER_LINE.min(remaining_occ),
                &mut capture_budget,
            );
            if line.submatches.is_empty() {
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
            total_occurrences += line.submatches.len();
            lines.push(line);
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
            let (line, line_trunc) = SearchLine::from_source_line(
                line_number,
                split.text,
                &compiled,
                MAX_MATCHES_PER_LINE.min(remaining_occ),
                &mut capture_budget,
            );
            if line.submatches.is_empty() {
                continue;
            }
            if line_trunc {
                truncated = true;
            }
            total_lines += 1;
            total_occurrences += line.submatches.len();
            lines.push(line);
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
    /// Optional test hook invoked at internal swap/rollback stages inside commit.
    #[cfg(test)]
    pub commit_stage_hook: Option<CommitStageHook<'a>>,
}

#[cfg(test)]
thread_local! {
    static SIMULATE_CRASH_AFTER_SWAP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SIMULATE_CRASH_AFTER_SWAP_HIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SIMULATE_RETENTION_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub type CommitStageHook<'a> = &'a dyn Fn(CommitHookStage, &Path);

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitHookStage {
    BeforeSwap,
    AfterSwapBeforeVerify,
    BeforeRollbackSwap,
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
    apply_replace_in_memory_bounded(
        text,
        query,
        replacement,
        targets,
        expected_sha256,
        MAX_REPLACE_FILE_BYTES,
    )
}

pub fn apply_replace_in_memory_bounded(
    text: &str,
    query: &Query,
    replacement: &str,
    targets: &[LineReplaceTarget],
    expected_sha256: Option<&str>,
    max_bytes: u64,
) -> Result<(String, usize), SkipReason> {
    if text.len() as u64 > max_bytes {
        return Err(SkipReason::TooLarge);
    }
    if let Some(expected) = expected_sha256
        && sha256_hex(text.as_bytes()) != expected
    {
        return Err(SkipReason::FileChangedSinceSearch);
    }
    let compiled = CompiledQuery::compile(query).map_err(SkipReason::IoError)?;
    replace_decoded_text_bounded(
        text,
        &compiled,
        replacement,
        targets,
        TextEncoding::Utf8,
        max_bytes,
    )
}

fn replace_decoded_text_bounded(
    text: &str,
    compiled: &CompiledQuery,
    replacement: &str,
    targets: &[LineReplaceTarget],
    encoding: TextEncoding,
    max_encoded_bytes: u64,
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
    let mut sink = BoundedTextSink::new(text.len(), encoding, max_encoded_bytes)?;
    let mut total = 0usize;
    for (idx, split) in lines.iter().enumerate() {
        if let Some((_, submatches)) = by_line.get(&((idx + 1) as u32)) {
            total += compiled.replace_line_selected_into(
                split.text,
                submatches,
                replacement,
                &mut sink,
            )?;
        } else {
            sink.push_str(split.text)?;
        }
        sink.push_str(split.ending)?;
    }
    Ok((sink.into_string(), total))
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
#[serde(tag = "kind")]
enum UndoJournalEntry {
    Prepared { relative_path: String, restore_dev: u64, restore_ino: u64 },
    Committed { relative_path: String },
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
    pub before_dev: u64,
    #[serde(default)]
    pub before_ino: u64,
    #[serde(default)]
    pub after_dev: u64,
    #[serde(default)]
    pub after_ino: u64,
    /// Staging subdirectory name inside the target's parent directory recorded in
    /// `Prepared` so crash recovery between `RENAME_SWAP` and verification can
    /// inspect and restore the actual displaced inode (P1 #3).
    #[serde(default)]
    pub stage_dir: String,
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
    retained_conflict_displaced: bool,
    files: Vec<ReplaceBackupFile>,
}

impl ActiveBackup<'_> {
    fn ensure_started(&mut self) -> Result<&unix_io::OwnedDirFd, SkipReason> {
        if self.batch_fd.is_none() {
            // Coordinate with prune_replace_backups: lock root shared while opening & locking batch.
            let _root_guard = unix_io::flock_shared_dup(self.root_fd)?;
            let dir_fd = unix_io::open_private_subdir(self.root_fd, self.batch_id, true)?;
            unix_io::flock_shared(&dir_fd)?;
            drop(_root_guard);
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
    let (new_text, replaced_count) = replace_decoded_text_bounded(
        &decoded,
        compiled,
        options.replacement,
        &target.lines,
        encoding,
        options.max_file_bytes,
    )?;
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

    // Phase 1: Stage replacement inside a private 0700 staging dir FIRST so we know the
    // real `(staged_dev, staged_ino)` and `stage_dir_name` before writing `Prepared` (P1 #3).
    let staged =
        unix_io::stage_in_parent(&parent_fd, &file_c, &new_bytes, &after_sha256, &stat, stat.mode)?;
    let staged_id = staged.staged_id;
    let stage_dir_for_journal = staged.stage_dir_name.clone();

    // Write backup blob and durable write-ahead journal entry with real staged identity BEFORE swap.
    let mut prepared_backup: Option<ReplaceBackupFile> = None;
    let mut displaced_name: Option<String> = None;
    if let Some(bk) = backup.as_mut() {
        let blob_idx = bk.next_blob_idx;
        bk.next_blob_idx += 1;
        let blob_name = format!("{blob_idx}.orig");
        let dir_fd = bk.ensure_started()?;
        unix_io::write_private_in_dir(dir_fd, &blob_name, &orig_bytes)?;
        let record = ReplaceBackupFile {
            relative_path: rel_str.to_owned(),
            backup_blob: blob_name,
            original_sha256: before_sha256.clone(),
            after_sha256: after_sha256.clone(),
            before_dev: stat.dev,
            before_ino: stat.ino,
            after_dev: staged_id.dev,
            after_ino: staged_id.ino,
            stage_dir: stage_dir_for_journal,
            mode: stat.mode,
            matches_replaced: replaced_count,
        };
        let mut line = serde_json::to_vec(&JournalEntry::Prepared { file: record.clone() })
            .map_err(|e| SkipReason::IoError(e.to_string()))?;
        line.push(b'\n');
        unix_io::append_private_in_dir(dir_fd, "journal.jsonl", &line)?;
        prepared_backup = Some(record);
        displaced_name = Some(format!("{blob_idx}.displaced"));
    }

    #[cfg(test)]
    if let Some(hook) = options.before_commit_hook {
        hook(&canon);
    }

    let abort_check = || options.should_abort_for_editor.is_some_and(|f| f(&canon));
    #[cfg(test)]
    let stage_hook = options.commit_stage_hook;
    let mut retained_in_batch = false;
    let retention_target =
        backup.as_ref().and_then(|bk| bk.batch_fd.as_ref()).zip(displaced_name.as_deref());
    let publish_res = staged.publish(
        root_fd,
        canon_worktree,
        rel_path,
        &parent_fd,
        &file_c,
        &stat,
        &before_sha256,
        options.max_file_bytes,
        &abort_check,
        retention_target,
        &mut retained_in_batch,
        #[cfg(test)]
        stage_hook.map(|h| (h, canon.as_path())),
    );
    if retained_in_batch && let Some(bk) = backup.as_mut() {
        bk.retained_conflict_displaced = true;
    }
    let committed_id = publish_res?;

    if let (Some(bk), Some(mut rec)) = (backup.as_mut(), prepared_backup) {
        rec.after_dev = committed_id.dev;
        rec.after_ino = committed_id.ino;
        rec.stage_dir.clear();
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
        retained_conflict_displaced: false,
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
        #[cfg(test)]
        if SIMULATE_CRASH_AFTER_SWAP_HIT.with(|f| f.replace(false)) {
            // Keep journal-only batch dir on disk without manifest, mirroring an abrupt crash.
            summary.backup_id = Some(batch_id);
            return summary;
        }
        let files = bk.files;
        if files.is_empty() && !bk.retained_conflict_displaced {
            if let Some(root_fd) = &backup_root_fd
                && let Ok(_root_guard) = unix_io::flock_shared_dup(root_fd)
                && unix_io::try_flock_exclusive(&dir_fd)
            {
                let _ = unix_io::remove_subdir_while_locked(root_fd, &dir_fd, &batch_id);
            }
            drop(dir_fd);
        } else if files.is_empty() {
            // Keep the batch directory intact through retention because a conflict
            // retained a live displaced inode inside it (Round 4 P1 #1).
            summary.backup_id = Some(batch_id);
            drop(dir_fd);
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
                    f.stage_dir.clear();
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

/// Load any pending restart-idempotency records from `undo_journal.jsonl`.
fn load_undo_journal(batch_fd: &unix_io::OwnedDirFd) -> HashMap<String, Vec<(u64, u64)>> {
    let mut out: HashMap<String, Vec<(u64, u64)>> = HashMap::new();
    let Ok(bytes) =
        unix_io::read_private_in_dir(batch_fd, "undo_journal.jsonl", MAX_REPLACE_FILE_BYTES)
    else {
        return out;
    };
    let Ok(text) = std::str::from_utf8(&bytes) else { return out };
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        if let Ok(UndoJournalEntry::Prepared { relative_path, restore_dev, restore_ino }) =
            serde_json::from_str::<UndoJournalEntry>(line)
            && restore_dev != 0
        {
            out.entry(relative_path).or_default().push((restore_dev, restore_ino));
        }
    }
    out
}

/// Propagate a verified Tempest-created identity transition (`old_id -> new_id`)
/// to any earlier un-restored batch for the same worktree so chained Undo succeeds cleanly (P2 #6).
fn propagate_chained_undo_identity(
    backup_root_fd: &unix_io::OwnedDirFd,
    current_batch_id: &str,
    worktree: &str,
    relative_path: &str,
    expected_sha: &str,
    old_id: (u64, u64),
    new_id: (u64, u64),
) -> Result<(), SkipReason> {
    let ((old_dev, old_ino), (new_dev, new_ino)) = (old_id, new_id);
    if old_dev == 0 || new_dev == 0 {
        return Ok(());
    }
    for name in unix_io::list_dir_names(backup_root_fd) {
        if name == current_batch_id || !is_tempest_batch_id(&name) {
            continue;
        }
        let Ok(other_fd) = unix_io::open_private_subdir(backup_root_fd, &name, false) else {
            continue;
        };
        if !unix_io::try_flock_exclusive(&other_fd) {
            continue;
        }
        let Ok((mut m, completed)) =
            load_or_recover_manifest(&other_fd, &name, MAX_REPLACE_FILE_BYTES)
        else {
            continue;
        };
        if !completed || m.worktree != worktree || m.restored_at_ms.is_some() {
            continue;
        }
        let mut updated = false;
        for f in &mut m.files {
            if f.relative_path == relative_path
                && !m.restored_paths.contains(&f.relative_path)
                && f.after_sha256 == expected_sha
                && f.after_dev == old_dev
                && f.after_ino == old_ino
            {
                f.after_dev = new_dev;
                f.after_ino = new_ino;
                updated = true;
            }
        }
        if updated {
            let json =
                serde_json::to_vec_pretty(&m).map_err(|e| SkipReason::IoError(e.to_string()))?;
            unix_io::write_private_in_dir_atomic(&other_fd, "manifest.json", &json)?;
        }
    }
    Ok(())
}

enum UndoFileOutcome {
    Restored {
        canon: PathBuf,
        new_dev: u64,
        new_ino: u64,
    },
    /// Prior interrupted Undo already swapped in the journaled restored inode; replay
    /// chained-undo identity propagation cleanly on restart (P2 #6).
    AlreadyRestored {
        new_dev: u64,
        new_ino: u64,
    },
    /// Interrupted Replace never published to disk (original inode still on disk).
    AlreadyOriginal,
}

#[allow(clippy::too_many_arguments)]
fn undo_one_disk_file(
    file: &ReplaceBackupFile,
    canon_worktree: &Path,
    root_fd: &unix_io::OwnedDirFd,
    batch_fd: &unix_io::OwnedDirFd,
    is_recovered_journal: bool,
    prior_undo_inodes: Option<&[(u64, u64)]>,
    dirty_paths: &HashSet<PathBuf>,
    should_abort_for_editor: Option<&(dyn Fn(&Path) -> bool + Send + Sync)>,
    max_file_bytes: u64,
    displaced_name: &str,
    #[cfg(test)] undo_stage_hook: Option<CommitStageHook<'_>>,
) -> Result<UndoFileOutcome, SkipReason> {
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

    // P1 #3: If recovering an interrupted Replace whose staging directory still exists
    // in `parent_fd`, reconcile BOTH sides of the interrupted exchange before falling
    // back to the older `0.orig` blob so a concurrent pre-swap save is never overwritten!
    // Round 4 P1 #2: Treat ANY non-empty per-file `stage_dir` as pending crash
    // reconciliation regardless of whether `manifest.json` was written on an
    // earlier skipped/cancelled recovery attempt. Clear `stage_dir` only after
    // durable reconciliation succeeds.
    if !file.stage_dir.is_empty()
        && let Some(reconciled) = unix_io::reconcile_interrupted_stage(
            root_fd,
            canon_worktree,
            &rel_path,
            &parent_fd,
            &file_c,
            &file.stage_dir,
            file,
            max_file_bytes,
        )?
    {
        return Ok(match reconciled {
            unix_io::ReconciledStage::RestoredFromStage { new_dev, new_ino } => {
                UndoFileOutcome::Restored { canon: canon_target, new_dev, new_ino }
            }
            unix_io::ReconciledStage::SwapNeverOccurredOriginalOnDisk => {
                UndoFileOutcome::AlreadyOriginal
            }
        });
    }

    let (current_bytes, current_stat) =
        unix_io::read_in_parent(&parent_fd, &file_c, max_file_bytes)?;
    let current_sha = sha256_hex(&current_bytes);
    if current_sha != file.after_sha256 {
        // 1. Restart-idempotent Undo (P2 #8): a prior interrupted Undo already swapped in
        //    the journaled restored inode and disk now holds the exact original bytes.
        if current_sha == file.original_sha256
            && prior_undo_inodes
                .is_some_and(|ids| ids.contains(&(current_stat.dev, current_stat.ino)))
        {
            return Ok(UndoFileOutcome::AlreadyRestored {
                new_dev: current_stat.dev,
                new_ino: current_stat.ino,
            });
        }
        // 2. Interrupted Replace journal whose swap never occurred: disk still has original
        //    bytes AND (when recorded) the original pre-replace inode.
        if is_recovered_journal
            && current_sha == file.original_sha256
            && (file.before_dev == 0
                || (current_stat.dev, current_stat.ino) == (file.before_dev, file.before_ino))
        {
            return Ok(UndoFileOutcome::AlreadyOriginal);
        }
        return Err(SkipReason::ChangedSinceReplace);
    }
    // Require BOTH exact hash AND exact non-zero published inode identity (P1 #3 & P1 #4).
    if file.after_dev == 0
        || (current_stat.dev, current_stat.ino) != (file.after_dev, file.after_ino)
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
    if should_abort_for_editor.is_some_and(|f| f(&canon_target)) {
        return Err(SkipReason::EditorBecameDirty);
    }

    // Phase 1: Stage restored bytes preserving current permissions & xattrs to obtain
    // the exact restored `(dev, ino)` before writing `undo_journal.jsonl` (P2 #8).
    let staged = unix_io::stage_in_parent(
        &parent_fd,
        &file_c,
        &orig_bytes,
        &file.original_sha256,
        &current_stat,
        current_stat.mode,
    )?;
    let restore_id = staged.staged_id;
    let mut jline = serde_json::to_vec(&UndoJournalEntry::Prepared {
        relative_path: file.relative_path.clone(),
        restore_dev: restore_id.dev,
        restore_ino: restore_id.ino,
    })
    .map_err(|e| SkipReason::IoError(e.to_string()))?;
    jline.push(b'\n');
    unix_io::append_private_in_dir(batch_fd, "undo_journal.jsonl", &jline)?;

    let mut _undo_retained = false;
    let abort_check = || should_abort_for_editor.is_some_and(|f| f(&canon_target));
    let committed_id = staged.publish(
        root_fd,
        canon_worktree,
        &rel_path,
        &parent_fd,
        &file_c,
        &current_stat,
        &current_sha,
        max_file_bytes,
        &abort_check,
        Some((batch_fd, displaced_name)),
        &mut _undo_retained,
        #[cfg(test)]
        undo_stage_hook.map(|h| (h, canon_target.as_path())),
    )?;

    let mut cline = serde_json::to_vec(&UndoJournalEntry::Committed {
        relative_path: file.relative_path.clone(),
    })
    .unwrap_or_default();
    cline.push(b'\n');
    let _ = unix_io::append_private_in_dir(batch_fd, "undo_journal.jsonl", &cline);

    Ok(UndoFileOutcome::Restored {
        canon: canon_target,
        new_dev: committed_id.dev,
        new_ino: committed_id.ino,
    })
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
    undo_replace_batch_inner(
        backup_dir,
        batch_id,
        worktree,
        dirty_paths,
        should_abort_for_editor,
        cancel,
        on_progress,
        MAX_REPLACE_FILE_BYTES,
        #[cfg(test)]
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn undo_replace_batch_inner(
    backup_dir: &Path,
    batch_id: &str,
    worktree: &Path,
    dirty_paths: &HashSet<PathBuf>,
    should_abort_for_editor: Option<&(dyn Fn(&Path) -> bool + Send + Sync)>,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(ReplaceProgress),
    max_file_bytes: u64,
    #[cfg(test)] undo_stage_hook: Option<CommitStageHook<'_>>,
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
    // Coordinate with prune_replace_backups: take root shared lock while opening & locking batch (P2 #10).
    let root_guard = match unix_io::flock_shared_dup(&backup_root_fd) {
        Ok(g) => g,
        Err(reason) => return fail(format!("Could not lock backup root: {reason}")),
    };
    let batch_fd = match unix_io::open_private_subdir(&backup_root_fd, batch_id, false) {
        Ok(fd) => fd,
        Err(_) => return fail("Replace backup not found".into()),
    };
    if let Err(reason) = unix_io::flock_shared(&batch_fd) {
        return fail(format!("Could not lock replace backup: {reason}"));
    }
    drop(root_guard);

    let (mut manifest, was_completed) =
        match load_or_recover_manifest(&batch_fd, batch_id, MAX_REPLACE_FILE_BYTES) {
            Ok(pair) => pair,
            Err(reason) => return fail(format!("Could not read replace backup: {reason}")),
        };
    if manifest.worktree != canon_worktree.to_string_lossy().as_ref() {
        return fail("Replace backup does not belong to this worktree".into());
    }
    let undo_journal = load_undo_journal(&batch_fd);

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
        let displaced_name = format!("undo-{idx}-{}.displaced", now_unix_ms());
        match undo_one_disk_file(
            file,
            &canon_worktree,
            &root_fd,
            &batch_fd,
            !was_completed,
            undo_journal.get(&file.relative_path).map(Vec::as_slice),
            dirty_paths,
            should_abort_for_editor,
            max_file_bytes,
            &displaced_name,
            #[cfg(test)]
            undo_stage_hook,
        ) {
            Ok(UndoFileOutcome::Restored { canon, new_dev, new_ino }) => {
                manifest.restored_paths.insert(file.relative_path.clone());
                for mf in &mut manifest.files {
                    if mf.relative_path == file.relative_path {
                        mf.stage_dir.clear();
                    }
                }
                summary.restored_files.push(canon);
                if let Err(reason) = propagate_chained_undo_identity(
                    &backup_root_fd,
                    batch_id,
                    &manifest.worktree,
                    &file.relative_path,
                    &file.original_sha256,
                    (file.before_dev, file.before_ino),
                    (new_dev, new_ino),
                ) {
                    summary.error =
                        Some(format!("Failed to update earlier undo history: {reason}"));
                }
            }
            Ok(UndoFileOutcome::AlreadyRestored { new_dev, new_ino }) => {
                manifest.restored_paths.insert(file.relative_path.clone());
                if let Err(reason) = propagate_chained_undo_identity(
                    &backup_root_fd,
                    batch_id,
                    &manifest.worktree,
                    &file.relative_path,
                    &file.original_sha256,
                    (file.before_dev, file.before_ino),
                    (new_dev, new_ino),
                ) {
                    summary.error =
                        Some(format!("Failed to update earlier undo history: {reason}"));
                }
            }
            Ok(UndoFileOutcome::AlreadyOriginal) => {
                manifest.restored_paths.insert(file.relative_path.clone());
                for mf in &mut manifest.files {
                    if mf.relative_path == file.relative_path {
                        mf.stage_dir.clear();
                    }
                }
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

/// Prune only positively identified Tempest replace backup batches older than
/// 7 days (including expired abandoned journal-only batches) or completed batches
/// beyond [`REPLACE_BACKUP_MAX_COUNT`]. Holds the exclusive root retention lock
/// and each batch's exclusive lock through directory removal so pruning never
/// races active Replace or Undo operations (P2 #10).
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
        // Completed batch (`manifest.json` present & valid): prune by age or count.
        if let Ok(bytes) =
            unix_io::read_private_in_dir(&batch_fd, "manifest.json", MAX_REPLACE_FILE_BYTES)
            && let Ok(m) = serde_json::from_slice::<ReplaceBackupManifest>(&bytes)
            && m.id == name
        {
            if now_ms.saturating_sub(m.created_at_ms) > max_age_ms {
                let _ = unix_io::remove_subdir_while_locked(&root_fd, &batch_fd, &name);
            } else {
                completed.push((m.created_at_ms, name));
            }
            continue;
        }
        // Valid abandoned journal-only batch (`meta.json` with matching ID): prune only
        // once expired (> 7 days) while holding both root and batch exclusive locks.
        if let Ok(meta_bytes) =
            unix_io::read_private_in_dir(&batch_fd, "meta.json", MAX_REPLACE_FILE_BYTES)
            && let Ok(header) = serde_json::from_slice::<BatchHeader>(&meta_bytes)
            && header.id == name
            && now_ms.saturating_sub(header.created_at_ms) > max_age_ms
        {
            let _ = unix_io::remove_subdir_while_locked(&root_fd, &batch_fd, &name);
        }
    }
    completed.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (_, name) in completed.into_iter().skip(REPLACE_BACKUP_MAX_COUNT) {
        if keep_id != Some(name.as_str())
            && let Ok(batch_fd) = unix_io::open_private_subdir(&root_fd, &name, false)
            && unix_io::try_flock_exclusive(&batch_fd)
        {
            let _ = unix_io::remove_subdir_while_locked(&root_fd, &batch_fd, &name);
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
    ctime: i64,
    ctime_nsec: i64,
}

impl FileIdentity {
    fn same_pre_swap_identity(&self, other: &Self) -> bool {
        self.same_post_swap_identity(other)
            && self.ctime == other.ctime
            && self.ctime_nsec == other.ctime_nsec
    }

    fn same_post_swap_identity(&self, other: &Self) -> bool {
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

    const MAX_XATTR_TOTAL_BYTES: usize = 4 * 1024 * 1024;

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

    /// Fail-closed ACL check: returns `Ok(())` ONLY when the OS explicitly reports
    /// no extended ACL (`ENOENT` / `EOPNOTSUPP` / `ENOTSUP`). Any present ACL or
    /// unexpected lookup error is refused (P1 #5).
    fn verify_no_extended_acl(fd: RawFd, label: &str) -> Result<(), SkipReason> {
        #[cfg(target_os = "macos")]
        unsafe {
            let acl = acl_get_fd_np(fd, ACL_TYPE_EXTENDED);
            if !acl.is_null() {
                let _ = acl_free(acl);
                return Err(SkipReason::UnsupportedPermissions(format!(
                    "{label} has an extended ACL"
                )));
            }
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::ENOENT | libc::EOPNOTSUPP | libc::ENOTSUP) => Ok(()),
                _ => Err(SkipReason::UnsupportedPermissions(format!(
                    "cannot verify ACLs on {label}: {err}"
                ))),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (fd, label);
            Ok(())
        }
    }

    type XattrList = Vec<(Vec<u8>, Vec<u8>)>;

    /// Read all extended attributes from `fd` into a deterministically sorted list
    /// of `(name, value)` pairs. Fails closed on error or if total bytes exceed limit (P1 #1, #4).
    fn read_xattrs_sorted(fd: RawFd) -> Result<XattrList, SkipReason> {
        #[cfg(target_os = "macos")]
        unsafe {
            let list_len = libc::flistxattr(fd, std::ptr::null_mut(), 0, 0);
            if list_len < 0 {
                let err = io::Error::last_os_error();
                return match err.raw_os_error() {
                    Some(libc::ENOTSUP | libc::EOPNOTSUPP) => Ok(Vec::new()),
                    _ => Err(SkipReason::UnsupportedPermissions(format!(
                        "cannot inspect extended attributes: {err}"
                    ))),
                };
            }
            if list_len == 0 {
                return Ok(Vec::new());
            }
            if list_len as usize > MAX_XATTR_TOTAL_BYTES {
                return Err(SkipReason::UnsupportedPermissions(
                    "extended attributes exceed size limit".into(),
                ));
            }
            let mut name_buf = vec![0u8; list_len as usize];
            let got = libc::flistxattr(
                fd,
                name_buf.as_mut_ptr().cast::<libc::c_char>(),
                name_buf.len(),
                0,
            );
            if got < 0 {
                return Err(SkipReason::UnsupportedPermissions(format!(
                    "cannot list extended attributes: {}",
                    io::Error::last_os_error()
                )));
            }
            name_buf.truncate(got as usize);
            let mut out = Vec::new();
            let mut total_bytes = 0usize;
            for raw_name in name_buf.split(|&b| b == 0).filter(|s| !s.is_empty()) {
                let name_c = CString::new(raw_name).map_err(|_| {
                    SkipReason::UnsupportedPermissions("invalid extended attribute name".into())
                })?;
                let val_len = libc::fgetxattr(fd, name_c.as_ptr(), std::ptr::null_mut(), 0, 0, 0);
                if val_len < 0 {
                    return Err(SkipReason::UnsupportedPermissions(format!(
                        "cannot read extended attribute: {}",
                        io::Error::last_os_error()
                    )));
                }
                let vlen = val_len as usize;
                total_bytes = total_bytes.saturating_add(vlen);
                if total_bytes > MAX_XATTR_TOTAL_BYTES {
                    return Err(SkipReason::UnsupportedPermissions(
                        "extended attributes exceed size limit".into(),
                    ));
                }
                let mut val = vec![0u8; vlen];
                if vlen > 0 {
                    let read_len = libc::fgetxattr(
                        fd,
                        name_c.as_ptr(),
                        val.as_mut_ptr().cast::<libc::c_void>(),
                        vlen,
                        0,
                        0,
                    );
                    if read_len < 0 {
                        return Err(SkipReason::UnsupportedPermissions(format!(
                            "cannot read extended attribute: {}",
                            io::Error::last_os_error()
                        )));
                    }
                    val.truncate(read_len as usize);
                }
                out.push((raw_name.to_vec(), val));
            }
            out.sort_by(|a, b| a.0.cmp(&b.0));
            Ok(out)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = fd;
            Ok(Vec::new())
        }
    }

    fn write_xattrs(dst_fd: RawFd, xattrs: &[(Vec<u8>, Vec<u8>)]) -> Result<(), SkipReason> {
        #[cfg(target_os = "macos")]
        unsafe {
            for (raw_name, val) in xattrs {
                let name_c = CString::new(raw_name.as_slice()).map_err(|_| {
                    SkipReason::UnsupportedPermissions("invalid extended attribute name".into())
                })?;
                if libc::fsetxattr(
                    dst_fd,
                    name_c.as_ptr(),
                    val.as_ptr().cast::<libc::c_void>(),
                    val.len(),
                    0,
                    0,
                ) != 0
                {
                    return Err(SkipReason::UnsupportedPermissions(format!(
                        "cannot preserve extended attribute: {}",
                        io::Error::last_os_error()
                    )));
                }
            }
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (dst_fd, xattrs);
            Ok(())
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

    /// Re-walk `rel_path`'s parent directory from `root_fd` with `O_NOFOLLOW` and verify
    /// that BOTH the checkout root AND the pinned `parent_fd` still match (P1 #2).
    pub(super) fn verify_parent_bound(
        root_fd: &OwnedDirFd,
        canon_worktree: &Path,
        rel_path: &Path,
        parent_fd: &OwnedDirFd,
    ) -> Result<(), SkipReason> {
        verify_root_matches_path(root_fd, canon_worktree)?;
        let (rewalked, _) = open_parent_dir_from_root(root_fd, rel_path)?;
        let mut st_a: libc::stat = unsafe { std::mem::zeroed() };
        let mut st_b: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(parent_fd.raw(), &mut st_a) } != 0
            || unsafe { libc::fstat(rewalked.raw(), &mut st_b) } != 0
        {
            return Err(SkipReason::FileChangedSinceSearch);
        }
        if st_a.st_dev != st_b.st_dev || st_a.st_ino != st_b.st_ino {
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

    /// Open a separate OFD (`openat(dir_fd, ".")`) and hold `LOCK_SH` on it so
    /// dropping the returned handle releases the shared lock cleanly.
    pub(super) fn flock_shared_dup(dir_fd: &OwnedDirFd) -> Result<OwnedDirFd, SkipReason> {
        let dot = cstr_str(".")?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
        let owned = OwnedDirFd(openat_fd(dir_fd.raw(), &dot, flags)?);
        flock_shared(&owned)?;
        Ok(owned)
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

    /// Enumerate directory entry names using a fresh independent open file description
    /// (`openat(dir_fd, ".")`) so repeated scans never share or exhaust a directory offset (P2 #6).
    pub(super) fn list_dir_names(dir_fd: &OwnedDirFd) -> Vec<String> {
        let Ok(dot) = cstr_str(".") else { return Vec::new() };
        let fd = unsafe {
            libc::openat(
                dir_fd.raw(),
                dot.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Vec::new();
        }
        let dirp = unsafe { libc::fdopendir(fd) };
        if dirp.is_null() {
            unsafe {
                libc::close(fd);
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
            ctime: st.st_ctime as i64,
            ctime_nsec: st.st_ctime_nsec as i64,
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

    /// Authenticate a displaced or published entry on ONE opened FD: verifies identity,
    /// data-fork SHA-256, absence of extended ACLs, AND exact equality of xattrs/resource forks.
    fn entry_matches_displaced_full(
        dir_fd: &OwnedDirFd,
        name_c: &CString,
        expected: &FileIdentity,
        expected_sha256: &str,
        expected_xattrs: &[(Vec<u8>, Vec<u8>)],
        max_bytes: u64,
    ) -> bool {
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        let Ok(owned) = openat_fd(dir_fd.raw(), name_c, flags) else { return false };
        let raw = owned.as_raw_fd();
        let Ok(id) = fstat_identity(raw) else { return false };
        if !id.same_post_swap_identity(expected) || id.size > max_bytes {
            return false;
        }
        if verify_no_extended_acl(raw, "displaced file").is_err() {
            return false;
        }
        match read_xattrs_sorted(raw) {
            Ok(actual_xattrs) if actual_xattrs == expected_xattrs => {}
            _ => return false,
        }
        let mut bytes = Vec::with_capacity((id.size as usize).min(1024 * 1024));
        if fs::File::from(owned).take(max_bytes + 1).read_to_end(&mut bytes).is_err() {
            return false;
        }
        if bytes.len() as u64 > max_bytes {
            return false;
        }
        sha256_hex(&bytes) == expected_sha256
    }

    pub(super) enum ReconciledStage {
        RestoredFromStage { new_dev: u64, new_ino: u64 },
        SwapNeverOccurredOriginalOnDisk,
    }

    /// Reconcile an interrupted Replace whose staging directory still exists in `parent_fd`
    /// (e.g., crash immediately after `RENAME_SWAP` before verification/rollback) (P1 #3).
    /// Check if `name_c` is positively absent (`ENOENT`) inside `dir_fd`.
    /// Returns `Ok(true)` if absent, `Ok(false)` if present, or `Err` on unexpected error.
    fn is_positively_absent(dir_fd: RawFd, name_c: &CString) -> Result<bool, io::Error> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatat(dir_fd, name_c.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) }
            == 0
        {
            return Ok(false);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOENT) { Ok(true) } else { Err(err) }
    }

    /// Reconcile an interrupted Replace whose staging directory still exists in `parent_fd`
    /// (e.g., crash immediately after `RENAME_SWAP` before verification/rollback) (Round 4 P1 #2, #3).
    /// Distinguishes positively absent (`ENOENT`) from unreadable / oversized / permission-denied
    /// staging entries so recovery NEVER silently falls back to stale `.orig` over ambiguous state.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn reconcile_interrupted_stage(
        root_fd: &OwnedDirFd,
        canon_worktree: &Path,
        rel_path: &Path,
        parent_fd: &OwnedDirFd,
        file_c: &CString,
        stage_dir_name: &str,
        file: &ReplaceBackupFile,
        max_bytes: u64,
    ) -> Result<Option<ReconciledStage>, SkipReason> {
        if !stage_dir_name.starts_with(".tempest-replace-stage.")
            || stage_dir_name.contains('/')
            || stage_dir_name.contains('\0')
        {
            return Err(SkipReason::BackupMissingOrCorrupt);
        }
        let stage_dir_c = cstr_str(stage_dir_name)?;
        match is_positively_absent(parent_fd.raw(), &stage_dir_c) {
            Ok(true) => return Ok(None),
            Ok(false) => {}
            Err(_) => {
                return Err(SkipReason::ConflictPreserved(format!("{stage_dir_name}/staged")));
            }
        }
        let stage_dir_fd = open_private_subdir(parent_fd, stage_dir_name, false)
            .map_err(|_| SkipReason::ConflictPreserved(format!("{stage_dir_name}/staged")))?;
        let staged_name_c = cstr_str("staged")?;
        match is_positively_absent(stage_dir_fd.raw(), &staged_name_c) {
            Ok(true) => return Ok(None),
            Ok(false) => {}
            Err(_) => {
                return Err(SkipReason::ConflictPreserved(format!("{stage_dir_name}/staged")));
            }
        }
        // Any error reading the existing `stage_dir/staged` (including `TooLarge` for a >20 MiB
        // displaced atomic save, `ReadOnly`, `NotARegularFile`, or I/O error) MUST refuse fallback
        // and preserve/report the recovery location!
        let (staged_bytes, staged_stat) = read_in_parent(&stage_dir_fd, &staged_name_c, max_bytes)
            .map_err(|_| SkipReason::ConflictPreserved(format!("{stage_dir_name}/staged")))?;
        let staged_sha = sha256_hex(&staged_bytes);
        let (cur_bytes, cur_stat) = read_in_parent(parent_fd, file_c, max_bytes)?;
        let cur_sha = sha256_hex(&cur_bytes);
        // Capture current xattrs & verify no ACL on `file_c` before swapping so rollback
        // authentication verifies metadata too.
        let cur_xattrs = {
            let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
            let cur_fd = openat_fd(parent_fd.raw(), file_c, flags)?;
            verify_no_extended_acl(cur_fd.as_raw_fd(), "published file")?;
            read_xattrs_sorted(cur_fd.as_raw_fd())?
        };

        // Case A: Swap never occurred (`stage_dir/staged` still holds Tempest's staged inode).
        if file.after_dev != 0
            && (staged_stat.dev, staged_stat.ino) == (file.after_dev, file.after_ino)
        {
            if staged_sha == file.after_sha256 {
                unsafe {
                    let _ = libc::unlinkat(stage_dir_fd.raw(), staged_name_c.as_ptr(), 0);
                    let _ =
                        libc::unlinkat(parent_fd.raw(), stage_dir_c.as_ptr(), libc::AT_REMOVEDIR);
                }
            }
            if cur_sha == file.original_sha256
                && (file.before_dev == 0
                    || (cur_stat.dev, cur_stat.ino) == (file.before_dev, file.before_ino))
            {
                return Ok(Some(ReconciledStage::SwapNeverOccurredOriginalOnDisk));
            }
            return Err(SkipReason::ChangedSinceReplace);
        }

        // Case B: Crash happened AFTER `RENAME_SWAP` before verification/rollback!
        // `file_c` holds Tempest's staged inode, while `stage_dir/staged` holds the ACTUAL
        // displaced pre-swap file (either the original OR a concurrent pre-swap atomic save!).
        if file.after_dev != 0
            && (cur_stat.dev, cur_stat.ino) == (file.after_dev, file.after_ino)
            && cur_sha == file.after_sha256
        {
            verify_parent_bound(root_fd, canon_worktree, rel_path, parent_fd)?;
            #[cfg(target_os = "macos")]
            {
                if unsafe {
                    renameatx_np(
                        stage_dir_fd.raw(),
                        staged_name_c.as_ptr(),
                        parent_fd.raw(),
                        file_c.as_ptr(),
                        RENAME_SWAP,
                    )
                } != 0
                {
                    return Err(map_open_error(io::Error::last_os_error()));
                }
                // Authenticate identity, SHA-256, ACLs, AND xattrs of our retired staged
                // replacement before unlinking; preserve if anything else landed there!
                let retired_is_ours = entry_matches_displaced_full(
                    &stage_dir_fd,
                    &staged_name_c,
                    &cur_stat,
                    &file.after_sha256,
                    &cur_xattrs,
                    max_bytes,
                );
                if !retired_is_ours {
                    return Err(SkipReason::ConflictPreserved(format!("{stage_dir_name}/staged")));
                }
                unsafe {
                    let _ = libc::unlinkat(stage_dir_fd.raw(), staged_name_c.as_ptr(), 0);
                    let _ =
                        libc::unlinkat(parent_fd.raw(), stage_dir_c.as_ptr(), libc::AT_REMOVEDIR);
                    let _ = libc::fsync(parent_fd.raw());
                }
                return Ok(Some(ReconciledStage::RestoredFromStage {
                    new_dev: staged_stat.dev,
                    new_ino: staged_stat.ino,
                }));
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = (stage_dir_c, staged_stat, cur_xattrs);
                return Err(SkipReason::ConflictPreserved(format!("{stage_dir_name}/staged")));
            }
        }

        // Destination was modified independently while a displaced version sits in `stage_dir`:
        // preserve `stage_dir/staged` untouched and report conflict!
        Err(SkipReason::ConflictPreserved(format!("{stage_dir_name}/staged")))
    }

    /// Prepared replacement staged inside a private `0700` staging directory with
    /// known `(staged_dev, staged_ino)` and captured xattrs before journaling or swapping.
    pub(super) struct StagedCommit<'a> {
        parent_fd: &'a OwnedDirFd,
        pub(super) stage_dir_name: String,
        stage_dir_c: CString,
        stage_dir_fd: OwnedDirFd,
        staged_name_c: CString,
        pub(super) staged_id: FileIdentity,
        staged_xattrs: Vec<(Vec<u8>, Vec<u8>)>,
        after_sha256: String,
        cleaned: bool,
    }

    impl Drop for StagedCommit<'_> {
        fn drop(&mut self) {
            if self.cleaned {
                return;
            }
            // Only remove unswapped staged file if it still holds our exact staged inode.
            if fstatat_identity(self.stage_dir_fd.raw(), &self.staged_name_c)
                .is_ok_and(|id| id.same_pre_swap_identity(&self.staged_id))
            {
                unsafe {
                    let _ = libc::unlinkat(self.stage_dir_fd.raw(), self.staged_name_c.as_ptr(), 0);
                    let _ = libc::unlinkat(
                        self.parent_fd.raw(),
                        self.stage_dir_c.as_ptr(),
                        libc::AT_REMOVEDIR,
                    );
                }
            }
        }
    }

    /// Phase 1 of commit: verify target permissions/ACLs/ownership, create a private
    /// `0700` staging subdir, write+sync new bytes, copy xattrs/group/mode, and verify
    /// that neither the staging dir nor the staged file inherited any ACL.
    pub(super) fn stage_in_parent<'a>(
        parent_fd: &'a OwnedDirFd,
        file_c: &CString,
        bytes: &[u8],
        after_sha256: &str,
        expected: &FileIdentity,
        desired_mode: u32,
    ) -> Result<StagedCommit<'a>, SkipReason> {
        // 1. Open target O_RDWR | O_NOFOLLOW to verify writability, ACLs, identity, and read xattrs.
        let rw_flags = libc::O_RDWR | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        let target_fd = openat_fd(parent_fd.raw(), file_c, rw_flags)?;
        let cur_id = fstat_identity(target_fd.as_raw_fd())?;
        verify_no_extended_acl(target_fd.as_raw_fd(), "target file")?;
        if !cur_id.same_pre_swap_identity(expected) {
            return Err(SkipReason::FileChangedSinceSearch);
        }
        let my_uid = unsafe { libc::geteuid() };
        if cur_id.uid != my_uid {
            return Err(SkipReason::UnsupportedPermissions("file owned by another user".into()));
        }

        // 2. Create private 0700 staging directory inside parent_fd.
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let (stage_dir_name, stage_dir_c) = loop {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos =
                SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
            let name = format!(".tempest-replace-stage.{}.{n}.{nanos}", std::process::id());
            let name_c = cstr_str(&name)?;
            if unsafe { libc::mkdirat(parent_fd.raw(), name_c.as_ptr(), 0o700) } == 0 {
                break (name, name_c);
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::AlreadyExists || n >= 1000 {
                return Err(map_open_error(err));
            }
        };

        let stage_dir_fd = match open_private_subdir(parent_fd, &stage_dir_name, false) {
            Ok(fd) => fd,
            Err(reason) => {
                unsafe {
                    let _ =
                        libc::unlinkat(parent_fd.raw(), stage_dir_c.as_ptr(), libc::AT_REMOVEDIR);
                }
                return Err(reason);
            }
        };

        // 3. Create 0600 staged file inside our private 0700 staging dir.
        let staged_name_c = cstr_str("staged")?;
        let tmp_flags =
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let tmp_raw_fd = unsafe {
            libc::openat(
                stage_dir_fd.raw(),
                staged_name_c.as_ptr(),
                tmp_flags,
                0o600 as libc::c_uint,
            )
        };
        if tmp_raw_fd < 0 {
            let err = map_open_error(io::Error::last_os_error());
            unsafe {
                let _ = libc::unlinkat(parent_fd.raw(), stage_dir_c.as_ptr(), libc::AT_REMOVEDIR);
            }
            return Err(err);
        }
        let tmp_owned = unsafe { OwnedFd::from_raw_fd(tmp_raw_fd) };

        let setup = (|| -> Result<(FileIdentity, XattrList), SkipReason> {
            let mut tmp_file = fs::File::from(tmp_owned);
            tmp_file.write_all(bytes).map_err(|e| SkipReason::IoError(e.to_string()))?;
            let tmp_raw = tmp_file.as_raw_fd();
            // Capture and copy all extended attributes (resource forks, Finder tags, user xattrs).
            let xattrs = read_xattrs_sorted(target_fd.as_raw_fd())?;
            write_xattrs(tmp_raw, &xattrs)?;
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
            // Catch inherited ACLs on the staged file itself before publication (P1 #5).
            verify_no_extended_acl(tmp_raw, "staged file")?;
            tmp_file.sync_all().map_err(|e| SkipReason::IoError(e.to_string()))?;
            let tmp_id = fstat_identity(tmp_raw)?;
            let name_id = fstatat_identity(stage_dir_fd.raw(), &staged_name_c)?;
            if !name_id.same_pre_swap_identity(&tmp_id) {
                return Err(SkipReason::FileChangedSinceSearch);
            }
            Ok((tmp_id, xattrs))
        })();
        drop(target_fd);

        match setup {
            Ok((staged_id, staged_xattrs)) => Ok(StagedCommit {
                parent_fd,
                stage_dir_name,
                stage_dir_c,
                stage_dir_fd,
                staged_name_c,
                staged_id,
                staged_xattrs,
                after_sha256: after_sha256.to_owned(),
                cleaned: false,
            }),
            Err(reason) => {
                unsafe {
                    let _ = libc::unlinkat(stage_dir_fd.raw(), staged_name_c.as_ptr(), 0);
                    let _ =
                        libc::unlinkat(parent_fd.raw(), stage_dir_c.as_ptr(), libc::AT_REMOVEDIR);
                }
                Err(reason)
            }
        }
    }

    impl StagedCommit<'_> {
        /// Phase 2 of commit: re-verify parent binding, swap from private staging dir,
        /// authenticate both displaced (including xattrs/resource fork/ACL) and published
        /// entries, retain the live displaced inode in private batch storage when available
        /// so open-FD writers never flush to an unlinked file, and never return silent Ok on
        /// final conflict (P1 #1, #2, #3).
        #[allow(clippy::too_many_arguments)]
        pub(super) fn publish(
            mut self,
            root_fd: &OwnedDirFd,
            canon_worktree: &Path,
            rel_path: &Path,
            parent_fd: &OwnedDirFd,
            file_c: &CString,
            expected: &FileIdentity,
            expected_sha256: &str,
            max_bytes: u64,
            should_abort_for_editor: &dyn Fn() -> bool,
            displaced_retention: Option<(&OwnedDirFd, &str)>,
            retained_in_batch: &mut bool,
            #[cfg(test)] stage_hook: Option<(CommitStageHook<'_>, &Path)>,
        ) -> Result<FileIdentity, SkipReason> {
            verify_parent_bound(root_fd, canon_worktree, rel_path, parent_fd)?;
            if should_abort_for_editor() {
                return Err(SkipReason::EditorBecameDirty);
            }
            // Confirm our staged entry inside our private 0700 dir is still intact.
            if !fstatat_identity(self.stage_dir_fd.raw(), &self.staged_name_c)
                .is_ok_and(|id| id.same_pre_swap_identity(&self.staged_id))
            {
                return Err(SkipReason::FileChangedSinceSearch);
            }

            #[cfg(test)]
            if let Some((hook, path)) = stage_hook {
                hook(CommitHookStage::BeforeSwap, path);
            }

            #[cfg(target_os = "macos")]
            {
                if unsafe {
                    renameatx_np(
                        self.stage_dir_fd.raw(),
                        self.staged_name_c.as_ptr(),
                        parent_fd.raw(),
                        file_c.as_ptr(),
                        RENAME_SWAP,
                    )
                } != 0
                {
                    return Err(map_open_error(io::Error::last_os_error()));
                }

                #[cfg(test)]
                if SIMULATE_CRASH_AFTER_SWAP.with(|f| f.replace(false)) {
                    // Simulate abrupt process stop right after `RENAME_SWAP` before verification/rollback.
                    SIMULATE_CRASH_AFTER_SWAP_HIT.with(|f| f.set(true));
                    self.cleaned = true;
                    return Err(SkipReason::IoError("simulated crash after swap".into()));
                }

                #[cfg(test)]
                if let Some((hook, path)) = stage_hook {
                    hook(CommitHookStage::AfterSwapBeforeVerify, path);
                }

                let displaced_ok = entry_matches_displaced_full(
                    &self.stage_dir_fd,
                    &self.staged_name_c,
                    expected,
                    expected_sha256,
                    &self.staged_xattrs,
                    max_bytes,
                );
                let target_is_ours = entry_matches_displaced_full(
                    parent_fd,
                    file_c,
                    &self.staged_id,
                    &self.after_sha256,
                    &self.staged_xattrs,
                    max_bytes,
                );
                let parent_bound_ok =
                    verify_parent_bound(root_fd, canon_worktree, rel_path, parent_fd).is_ok();
                let editor_aborted = should_abort_for_editor();
                let mut retention_failed = false;

                if displaced_ok && target_is_ours && parent_bound_ok && !editor_aborted {
                    // When backup retention is enabled, move the live displaced inode into
                    // private `0700` batch storage so any writer holding an open FD to the
                    // original inode flushes to a linked file through retention. If retention
                    // fails (e.g. EXDEV across volumes), NEVER unlink the displaced inode —
                    // roll back cleanly instead (Round 4 P1 #1).
                    if let Some((batch_fd, disp_name)) = displaced_retention {
                        #[cfg(test)]
                        let force_fail = SIMULATE_RETENTION_FAILURE.with(|f| f.replace(false));
                        #[cfg(not(test))]
                        let force_fail = false;
                        let moved_to_batch = !force_fail
                            && cstr_str(disp_name).is_ok_and(|disp_c| unsafe {
                                libc::renameat(
                                    self.stage_dir_fd.raw(),
                                    self.staged_name_c.as_ptr(),
                                    batch_fd.raw(),
                                    disp_c.as_ptr(),
                                ) == 0
                            });
                        if moved_to_batch {
                            *retained_in_batch = true;
                            unsafe {
                                let _ = libc::unlinkat(
                                    parent_fd.raw(),
                                    self.stage_dir_c.as_ptr(),
                                    libc::AT_REMOVEDIR,
                                );
                                let _ = libc::fsync(parent_fd.raw());
                            }
                            self.cleaned = true;
                            return Ok(self.staged_id);
                        }
                        retention_failed = true;
                    } else if entry_matches_displaced_full(
                        &self.stage_dir_fd,
                        &self.staged_name_c,
                        expected,
                        expected_sha256,
                        &self.staged_xattrs,
                        max_bytes,
                    ) {
                        // Unbacked mode (no backup directory requested): re-authenticated on fresh FD.
                        unsafe {
                            let _ = libc::unlinkat(
                                self.stage_dir_fd.raw(),
                                self.staged_name_c.as_ptr(),
                                0,
                            );
                            let _ = libc::unlinkat(
                                parent_fd.raw(),
                                self.stage_dir_c.as_ptr(),
                                libc::AT_REMOVEDIR,
                            );
                            let _ = libc::fsync(parent_fd.raw());
                        }
                        self.cleaned = true;
                        return Ok(self.staged_id);
                    }
                }

                // Conflict / rollback path: NEVER unlink unauthenticated data or metadata edits!
                #[cfg(test)]
                if let Some((hook, path)) = stage_hook {
                    hook(CommitHookStage::BeforeRollbackSwap, path);
                }

                // Authenticate published replacement with FULL metadata (identity, SHA-256, ACLs,
                // AND xattrs) so a Finder tag / resource fork / ACL edit on the published file
                // is never overwritten or unlinked during rollback (Round 4 P1 #4).
                let still_ours = entry_matches_displaced_full(
                    parent_fd,
                    file_c,
                    &self.staged_id,
                    &self.after_sha256,
                    &self.staged_xattrs,
                    max_bytes,
                );
                if still_ours {
                    let swapped_back = unsafe {
                        renameatx_np(
                            self.stage_dir_fd.raw(),
                            self.staged_name_c.as_ptr(),
                            parent_fd.raw(),
                            file_c.as_ptr(),
                            RENAME_SWAP,
                        )
                    } == 0;
                    if swapped_back {
                        // Authenticate what landed in stage_dir/"staged" AFTER rollback with FULL
                        // metadata (identity, SHA-256, ACLs, AND xattrs) before unlinking!
                        let retired_is_ours = entry_matches_displaced_full(
                            &self.stage_dir_fd,
                            &self.staged_name_c,
                            &self.staged_id,
                            &self.after_sha256,
                            &self.staged_xattrs,
                            max_bytes,
                        );
                        if retired_is_ours {
                            unsafe {
                                let _ = libc::unlinkat(
                                    self.stage_dir_fd.raw(),
                                    self.staged_name_c.as_ptr(),
                                    0,
                                );
                                let _ = libc::unlinkat(
                                    parent_fd.raw(),
                                    self.stage_dir_c.as_ptr(),
                                    libc::AT_REMOVEDIR,
                                );
                            }
                            self.cleaned = true;
                            return Err(if editor_aborted {
                                SkipReason::EditorBecameDirty
                            } else if retention_failed {
                                SkipReason::IoError(
                                    "cannot retain displaced file in backup storage".into(),
                                )
                            } else {
                                SkipReason::FileChangedSinceSearch
                            });
                        }
                        // A second concurrent save or metadata edit landed in stage_dir/"staged"!
                        // Preserve it untouched and report its path to the user.
                        self.cleaned = true;
                        return Err(SkipReason::ConflictPreserved(format!(
                            "{}/staged",
                            self.stage_dir_name
                        )));
                    }
                } else if displaced_ok {
                    // Target was overwritten (or metadata-edited) concurrently while displaced is
                    // only the obsolete original: keep the newer target and retain/retire original.
                    if entry_matches_displaced_full(
                        &self.stage_dir_fd,
                        &self.staged_name_c,
                        expected,
                        expected_sha256,
                        &self.staged_xattrs,
                        max_bytes,
                    ) {
                        if let Some((batch_fd, disp_name)) = displaced_retention {
                            let moved = cstr_str(disp_name).is_ok_and(|disp_c| unsafe {
                                libc::renameat(
                                    self.stage_dir_fd.raw(),
                                    self.staged_name_c.as_ptr(),
                                    batch_fd.raw(),
                                    disp_c.as_ptr(),
                                ) == 0
                            });
                            if moved {
                                *retained_in_batch = true;
                                unsafe {
                                    let _ = libc::unlinkat(
                                        parent_fd.raw(),
                                        self.stage_dir_c.as_ptr(),
                                        libc::AT_REMOVEDIR,
                                    );
                                }
                                self.cleaned = true;
                                return Err(SkipReason::FileChangedSinceSearch);
                            }
                            // Could not move to batch: preserve untouched in stage_dir!
                        } else {
                            unsafe {
                                let _ = libc::unlinkat(
                                    self.stage_dir_fd.raw(),
                                    self.staged_name_c.as_ptr(),
                                    0,
                                );
                                let _ = libc::unlinkat(
                                    parent_fd.raw(),
                                    self.stage_dir_c.as_ptr(),
                                    libc::AT_REMOVEDIR,
                                );
                            }
                            self.cleaned = true;
                            return Err(SkipReason::FileChangedSinceSearch);
                        }
                    }
                }

                // Both target and staged entry are ambiguous/concurrent saves: preserve staged copy!
                self.cleaned = true;
                Err(SkipReason::ConflictPreserved(format!("{}/staged", self.stage_dir_name)))
            }

            #[cfg(not(target_os = "macos"))]
            {
                let _ = (expected_sha256, max_bytes, displaced_retention, retained_in_batch);
                if should_abort_for_editor() {
                    return Err(SkipReason::EditorBecameDirty);
                }
                if !fstatat_identity(parent_fd.raw(), file_c)?.same_pre_swap_identity(expected) {
                    return Err(SkipReason::FileChangedSinceSearch);
                }
                if unsafe {
                    libc::renameat(
                        self.stage_dir_fd.raw(),
                        self.staged_name_c.as_ptr(),
                        parent_fd.raw(),
                        file_c.as_ptr(),
                    )
                } != 0
                {
                    return Err(map_open_error(io::Error::last_os_error()));
                }
                unsafe {
                    let _ = libc::unlinkat(
                        parent_fd.raw(),
                        self.stage_dir_c.as_ptr(),
                        libc::AT_REMOVEDIR,
                    );
                    let _ = libc::fsync(parent_fd.raw());
                }
                self.cleaned = true;
                Ok(self.staged_id)
            }
        }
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
        verify_no_extended_acl(fd, label)?;
        Ok(())
    }

    /// Create (with 0700 atomically at creation) and open a private directory
    /// with `O_NOFOLLOW | O_DIRECTORY`, verifying ownership, 0700 mode, and no ACLs.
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

    fn verify_private_file_fd(fd: RawFd, id: &FileIdentity, name: &str) -> Result<(), SkipReason> {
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
        verify_no_extended_acl(fd, name)?;
        Ok(())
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
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        let id = fstat_identity(owned.as_raw_fd())?;
        if let Err(reason) = verify_private_file_fd(owned.as_raw_fd(), &id, name) {
            drop(owned);
            unsafe {
                let _ = libc::unlinkat(dir_fd.raw(), name_c.as_ptr(), 0);
            }
            return Err(reason);
        }
        let mut file = fs::File::from(owned);
        file.write_all(bytes).map_err(|e| SkipReason::IoError(e.to_string()))?;
        file.sync_all().map_err(|e| SkipReason::IoError(e.to_string()))?;
        unsafe {
            let _ = libc::fsync(dir_fd.raw());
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
        verify_private_file_fd(owned.as_raw_fd(), &id, name)?;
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
        verify_private_file_fd(owned.as_raw_fd(), &id, name)?;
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

    /// Empty and remove an already-opened, exclusively flocked batch subdirectory
    /// WITHOUT releasing its exclusive lock until after `AT_REMOVEDIR` completes (P2 #10).
    pub(super) fn remove_subdir_while_locked(
        parent_fd: &OwnedDirFd,
        sub_fd: &OwnedDirFd,
        name: &str,
    ) -> Result<(), SkipReason> {
        for entry_name in list_dir_names(sub_fd) {
            if let Ok(ent_c) = cstr_str(&entry_name) {
                unsafe {
                    let _ = libc::unlinkat(sub_fd.raw(), ent_c.as_ptr(), 0);
                }
            }
        }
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
            commit_stage_hook: None,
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
            commit_stage_hook: None,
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
            commit_stage_hook: None,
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
            commit_stage_hook: None,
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
            commit_stage_hook: None,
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
            commit_stage_hook: None,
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
        assert_eq!(line.cropped_windows.len(), MAX_MATCHES_PER_LINE);
        assert!(
            line.cropped_windows.iter().all(|w| w.window_text.len() <= MAX_PREVIEW_LINE_BYTES + 16)
        );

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

    #[test]
    fn swap_rollback_interleavings_never_delete_concurrent_saves() {
        // P1 #1: Exercise real swap/rollback interleavings:
        // (a) Same-size atomic save right before swap -> swap detects mismatch, rolls back, keeps save.
        // (b) In-place write to our published replacement right after swap -> detected by identity+hash.
        // (c) Second concurrent atomic save right before rollback -> preserved, NEVER unlinked!
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("swap.txt");
        let query = q("old", false, true);

        // (a) Same-size atomic save at BeforeSwap (exact same byte length as "old_1\n").
        fs::write(&f, "old_1\n").unwrap();
        let hook_a = |stage: CommitHookStage, path: &Path| {
            if stage == CommitHookStage::BeforeSwap {
                let tmp = path.with_extension("concurrent");
                fs::write(&tmp, "usr_1\n").unwrap();
                fs::rename(&tmp, path).unwrap();
            }
        };
        let opts_a = ReplaceOptions {
            worktree: dir.path(),
            query: &query,
            replacement: "new",
            backup_dir: None,
            cancel: None,
            should_abort_for_editor: None,
            max_file_bytes: MAX_REPLACE_FILE_BYTES,
            before_commit_hook: None,
            commit_stage_hook: Some(&hook_a),
        };
        let s_a = apply_replace_with_progress(
            &[file_t(&f, None, vec![line_t(1, Some("old_1"), &[(0, (0, 3))])])],
            &opts_a,
            &mut |_| {},
        );
        assert!(s_a.replaced_files.is_empty());
        assert_eq!(s_a.skipped_files[0].reason, SkipReason::FileChangedSinceSearch);
        assert_eq!(fs::read_to_string(&f).unwrap(), "usr_1\n");

        // (b) In-place write to our published replacement at AfterSwapBeforeVerify (same inode!).
        fs::write(&f, "old_2\n").unwrap();
        let hook_b = |stage: CommitHookStage, path: &Path| {
            if stage == CommitHookStage::AfterSwapBeforeVerify {
                let mut file = fs::OpenOptions::new().write(true).open(path).unwrap();
                file.write_all(b"INPLC\n").unwrap();
                file.sync_all().unwrap();
            }
        };
        let opts_b = ReplaceOptions {
            worktree: dir.path(),
            query: &query,
            replacement: "new",
            backup_dir: None,
            cancel: None,
            should_abort_for_editor: None,
            max_file_bytes: MAX_REPLACE_FILE_BYTES,
            before_commit_hook: None,
            commit_stage_hook: Some(&hook_b),
        };
        let s_b = apply_replace_with_progress(
            &[file_t(&f, None, vec![line_t(1, Some("old_2"), &[(0, (0, 3))])])],
            &opts_b,
            &mut |_| {},
        );
        assert!(s_b.replaced_files.is_empty());
        assert_eq!(s_b.skipped_files[0].reason, SkipReason::FileChangedSinceSearch);
        assert_eq!(fs::read_to_string(&f).unwrap(), "INPLC\n");

        // (c) Concurrent save at BeforeSwap AND a SECOND atomic save at BeforeRollbackSwap!
        // Rollback must NOT delete either concurrent save!
        fs::write(&f, "old_3\n").unwrap();
        let hook_c = |stage: CommitHookStage, path: &Path| {
            if stage == CommitHookStage::BeforeSwap {
                let tmp = path.with_extension("c1");
                fs::write(&tmp, "save1\n").unwrap();
                fs::rename(&tmp, path).unwrap();
            } else if stage == CommitHookStage::BeforeRollbackSwap {
                let tmp = path.with_extension("c2");
                fs::write(&tmp, "save2\n").unwrap();
                fs::rename(&tmp, path).unwrap();
            }
        };
        let opts_c = ReplaceOptions {
            worktree: dir.path(),
            query: &query,
            replacement: "new",
            backup_dir: None,
            cancel: None,
            should_abort_for_editor: None,
            max_file_bytes: MAX_REPLACE_FILE_BYTES,
            before_commit_hook: None,
            commit_stage_hook: Some(&hook_c),
        };
        let s_c = apply_replace_with_progress(
            &[file_t(&f, None, vec![line_t(1, Some("old_3"), &[(0, (0, 3))])])],
            &opts_c,
            &mut |_| {},
        );
        assert!(s_c.replaced_files.is_empty());
        assert_eq!(fs::read_to_string(&f).unwrap(), "save2\n", "latest save kept at target");
        match &s_c.skipped_files[0].reason {
            SkipReason::ConflictPreserved(rel_copy) => {
                let preserved = dir.path().join(rel_copy);
                assert_eq!(
                    fs::read_to_string(&preserved).unwrap(),
                    "save1\n",
                    "first concurrent save preserved in staging dir, never unlinked"
                );
            }
            other => panic!("expected ConflictPreserved, got {other:?}"),
        }
    }

    #[test]
    fn moving_parent_directory_while_root_is_stable_refuses_commit() {
        // P1 #2: Keep worktree root stable, move `wt/sub` outside `wt` before swap.
        let root = tempfile::tempdir().unwrap();
        let (wt, outside) = (root.path().join("wt"), root.path().join("outside"));
        let sub = wt.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let f = sub.join("leaf.txt");
        fs::write(&f, "old leaf\n").unwrap();

        let sub_ref = sub.clone();
        let moved_sub = outside.join("sub");
        let hook = |_: &Path| {
            fs::rename(&sub_ref, &moved_sub).unwrap();
            fs::create_dir_all(&sub_ref).unwrap();
            fs::write(sub_ref.join("leaf.txt"), "recreated\n").unwrap();
        };
        let query = q("old", false, true);
        let opts = ReplaceOptions {
            worktree: &wt,
            query: &query,
            replacement: "new",
            backup_dir: None,
            cancel: None,
            should_abort_for_editor: None,
            max_file_bytes: MAX_REPLACE_FILE_BYTES,
            before_commit_hook: Some(&hook),
            commit_stage_hook: None,
        };
        let s = apply_replace_with_progress(
            &[file_t(&f, None, vec![line_t(1, Some("old leaf"), &[(0, (0, 3))])])],
            &opts,
            &mut |_| {},
        );
        assert!(s.replaced_files.is_empty());
        assert_eq!(s.skipped_files[0].reason, SkipReason::FileChangedSinceSearch);
        assert_eq!(fs::read_to_string(outside.join("sub/leaf.txt")).unwrap(), "old leaf\n");
        assert_eq!(fs::read_to_string(wt.join("sub/leaf.txt")).unwrap(), "recreated\n");
    }

    #[test]
    fn prepared_only_journal_refuses_independent_identical_save_and_recovers_published_inode() {
        // P1 #3: Prepared-only journal (no Committed record, no manifest.json) carries the
        // real staged inode: an independent write of identical after-bytes is REFUSED, while
        // the true published staged inode IS recovered and restored.
        let root = tempfile::tempdir().unwrap();
        let (wt, backups) = (root.path().join("wt"), root.path().join("backups"));
        fs::create_dir_all(&wt).unwrap();
        let f = wt.join("doc.txt");
        fs::write(&f, "old doc\n").unwrap();

        let s = run_replace(
            &wt,
            Some(&backups),
            &q("old", false, true),
            "new",
            &[file_t(&f, None, vec![line_t(1, Some("old doc"), &[(0, (0, 3))])])],
        );
        let batch_id = s.backup_id.unwrap();
        let batch_dir = backups.join(&batch_id);
        // Strip manifest.json AND strip Committed lines so only Prepared remains!
        fs::remove_file(batch_dir.join("manifest.json")).unwrap();
        let jtext = fs::read_to_string(batch_dir.join("journal.jsonl")).unwrap();
        let prepared_only: String = jtext
            .lines()
            .filter(|l| l.contains("\"Prepared\""))
            .map(|l| format!("{l}\n"))
            .collect();
        fs::write(batch_dir.join("journal.jsonl"), &prepared_only).unwrap();
        fs::set_permissions(batch_dir.join("journal.jsonl"), fs::Permissions::from_mode(0o600))
            .unwrap();

        // Case A: An independent writer replaces doc.txt with identical "new doc\n" (new inode).
        let indep_tmp = wt.join("indep.tmp");
        fs::write(&indep_tmp, "new doc\n").unwrap();
        fs::rename(&indep_tmp, &f).unwrap();
        let u_refused =
            undo_replace_batch(&backups, &batch_id, &wt, &HashSet::new(), None, None, &mut |_| {});
        assert!(u_refused.restored_files.is_empty());
        assert_eq!(u_refused.skipped_files[0].reason, SkipReason::ChangedSinceReplace);
        assert_eq!(fs::read_to_string(&f).unwrap(), "new doc\n");

        // Case B: Fresh replace, Prepared-only journal, real staged inode still on disk -> recovers!
        let f2 = wt.join("doc2.txt");
        fs::write(&f2, "old two\n").unwrap();
        let s2 = run_replace(
            &wt,
            Some(&backups),
            &q("old", false, true),
            "new",
            &[file_t(&f2, None, vec![line_t(1, Some("old two"), &[(0, (0, 3))])])],
        );
        let b2 = s2.backup_id.unwrap();
        let b2_dir = backups.join(&b2);
        fs::remove_file(b2_dir.join("manifest.json")).unwrap();
        let j2 = fs::read_to_string(b2_dir.join("journal.jsonl")).unwrap();
        let prep2: String =
            j2.lines().filter(|l| l.contains("\"Prepared\"")).map(|l| format!("{l}\n")).collect();
        fs::write(b2_dir.join("journal.jsonl"), &prep2).unwrap();
        fs::set_permissions(b2_dir.join("journal.jsonl"), fs::Permissions::from_mode(0o600))
            .unwrap();
        let u_ok = undo_replace_batch(&backups, &b2, &wt, &HashSet::new(), None, None, &mut |_| {});
        assert_eq!(u_ok.restored_files.len(), 1);
        assert_eq!(fs::read_to_string(&f2).unwrap(), "old two\n");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_xattrs_resource_fork_and_inherited_acls_are_handled() {
        // P1 #4 & P1 #5: Preserve user xattr + com.apple.ResourceFork across Replace AND Undo;
        // refuse backup dirs and target parent dirs carrying inherited ACLs.
        let root = tempfile::tempdir().unwrap();
        let (wt, backups) = (root.path().join("wt"), root.path().join("backups"));
        fs::create_dir_all(&wt).unwrap();
        let f = wt.join("meta.txt");
        fs::write(&f, "old meta\n").unwrap();

        let path_c = std::ffi::CString::new(f.to_str().unwrap()).unwrap();
        let tag_name = std::ffi::CString::new("com.tempest.test.tag").unwrap();
        let rsrc_name = std::ffi::CString::new("com.apple.ResourceFork").unwrap();
        let tag_val = b"custom-tag-payload";
        let rsrc_val = b"resource-fork-bytes";
        let set_tag = unsafe {
            libc::setxattr(
                path_c.as_ptr(),
                tag_name.as_ptr(),
                tag_val.as_ptr().cast(),
                tag_val.len(),
                0,
                0,
            )
        };
        let set_rsrc = unsafe {
            libc::setxattr(
                path_c.as_ptr(),
                rsrc_name.as_ptr(),
                rsrc_val.as_ptr().cast(),
                rsrc_val.len(),
                0,
                0,
            )
        };
        assert_eq!((set_tag, set_rsrc), (0, 0), "test xattrs attached");

        let s = run_replace(
            &wt,
            Some(&backups),
            &q("old", false, true),
            "new",
            &[file_t(&f, None, vec![line_t(1, Some("old meta"), &[(0, (0, 3))])])],
        );
        assert_eq!(s.replaced_files.len(), 1);
        let read_xattr = |name: &std::ffi::CString| -> Vec<u8> {
            let mut buf = vec![0u8; 64];
            let n = unsafe {
                libc::getxattr(
                    path_c.as_ptr(),
                    name.as_ptr(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    0,
                    0,
                )
            };
            assert!(n >= 0, "xattr {:?} preserved", name);
            buf.truncate(n as usize);
            buf
        };
        assert_eq!(read_xattr(&tag_name), tag_val);
        assert_eq!(read_xattr(&rsrc_name), rsrc_val);

        let batch_id = s.backup_id.unwrap();
        let u =
            undo_replace_batch(&backups, &batch_id, &wt, &HashSet::new(), None, None, &mut |_| {});
        assert_eq!(u.restored_files.len(), 1);
        assert_eq!(fs::read_to_string(&f).unwrap(), "old meta\n");
        assert_eq!(read_xattr(&tag_name), tag_val);
        assert_eq!(read_xattr(&rsrc_name), rsrc_val);

        // Inherited ACL on backup root AND on target parent dir must be refused fail-closed!
        let user = std::env::var("USER").unwrap_or_default();
        if !user.is_empty() {
            let acl_backup = root.path().join("acl_backups");
            fs::create_dir_all(&acl_backup).unwrap();
            fs::set_permissions(&acl_backup, fs::Permissions::from_mode(0o700)).unwrap();
            if std::process::Command::new("/bin/chmod")
                .args([
                    "+a",
                    &format!("user:{user} allow read,file_inherit,directory_inherit"),
                    acl_backup.to_str().unwrap(),
                ])
                .status()
                .is_ok_and(|st| st.success())
            {
                let bad_bk = run_replace(
                    &wt,
                    Some(&acl_backup),
                    &q("old", false, true),
                    "new",
                    &[file_t(&f, None, vec![line_t(1, Some("old meta"), &[(0, (0, 3))])])],
                );
                assert!(bad_bk.error.is_some(), "0700 backup dir with ACL must be rejected");
                let _ = std::process::Command::new("/bin/chmod")
                    .args(["-N", acl_backup.to_str().unwrap()])
                    .status();
            }

            let acl_parent = wt.join("acl_parent");
            fs::create_dir_all(&acl_parent).unwrap();
            let plain_child = acl_parent.join("child.txt");
            fs::write(&plain_child, "old child\n").unwrap();
            // Add inherited ACL to parent AFTER child exists so child has NO ACL yet,
            // but staged subdir & staged file WILL inherit an ACL!
            if std::process::Command::new("/bin/chmod")
                .args([
                    "+a",
                    &format!("user:{user} allow read,file_inherit,directory_inherit"),
                    acl_parent.to_str().unwrap(),
                ])
                .status()
                .is_ok_and(|st| st.success())
            {
                let res = run_replace(
                    &wt,
                    None,
                    &q("old", false, true),
                    "new",
                    &[file_t(
                        &plain_child,
                        None,
                        vec![line_t(1, Some("old child"), &[(0, (0, 3))])],
                    )],
                );
                assert!(res.replaced_files.is_empty());
                assert!(
                    matches!(res.skipped_files[0].reason, SkipReason::UnsupportedPermissions(_)),
                    "inherited ACL on staging must be refused"
                );
                let _ = std::process::Command::new("/bin/chmod")
                    .args(["-N", acl_parent.to_str().unwrap()])
                    .status();
            }
        }
    }

    #[test]
    fn bounded_expansion_huge_single_match_and_accurate_cropped_regex_previews() {
        // P1 #6: One match spanning a 200 KiB line is strictly hard-capped on both ends.
        let giant = "z".repeat(200 * 1024);
        let (cropped, (s, e)) = crop_snippet(&giant, (0, giant.len()), MAX_PREVIEW_LINE_BYTES);
        assert!(cropped.len() <= MAX_PREVIEW_LINE_BYTES + 16);
        assert!(s <= e && e <= cropped.len());

        // P1 #7: Huge pasted replacement is rejected BEFORE allocating past budget (disk + buffer)
        // and preview output is hard-capped.
        let huge_repl = "R".repeat(512 * 1024);
        let query = q("x", false, true);
        let compiled = CompiledQuery::compile(&query).unwrap();
        let line = "x ".repeat(10);
        let (preview_after, _) = compiled.preview_line_all(&line, &[0, 1, 2, 3, 4], &huge_repl, 10);
        assert!(preview_after.len() <= MAX_STORED_LINE_BYTES + MAX_PREVIEW_LINE_BYTES * 4 + 16);

        let targets = vec![line_t(
            1,
            Some(&line),
            &(0..10).map(|i| (i, (i * 2, i * 2 + 1))).collect::<Vec<_>>(),
        )];
        let mem_err =
            apply_replace_in_memory_bounded(&line, &query, &huge_repl, &targets, None, 1024 * 1024);
        assert_eq!(mem_err, Err(SkipReason::TooLarge));

        // P2 #11: Cropped regex preview on a > 5 KiB line uses original-line captures AND shows
        // neighboring selected matches inside the snippet window.
        let regex_q = q("(^a)|(a)", true, true);
        let regex_c = CompiledQuery::compile(&regex_q).unwrap();
        let long_line = format!("{}a a{}", "x".repeat(5_000), "y".repeat(500));
        let mut budget = CaptureBudget::default();
        let (sline, _) = SearchLine::from_source_line(
            1,
            &long_line,
            &regex_c,
            MAX_MATCHES_PER_LINE,
            &mut budget,
        );
        assert!(sline.line_truncated);
        assert_eq!(sline.submatches.len(), 2);
        let parsed = regex_c.parse_replacement("[$1|$2]");
        let preview = regex_c.preview_cropped_window(
            &sline.cropped_windows[0],
            &sline.match_groups,
            |_| true,
            &parsed,
        );
        // Group 1 (`^a`) did NOT match at offset 5000, so BOTH interior `a`s expand to `[|a]`!
        assert!(
            preview.after.contains("[|a] [|a]"),
            "expected accurate original-line captures & neighbor expansion, got: {}",
            preview.after
        );

        // P1 #4: 20 long lines x 100 clustered matches x 250 capture groups stays strictly
        // within global slot and byte budgets (captures stored once per match, never cloned into windows).
        let many_groups_pattern = format!("{}a", "()".repeat(250));
        let many_q = q(&many_groups_pattern, true, true);
        let many_c = CompiledQuery::compile(&many_q).unwrap();
        let clustered = format!("{}{}", "x".repeat(5_000), "a".repeat(120));
        let mut big_budget = CaptureBudget::default();
        let mut total_slots = 0usize;
        let mut total_bytes = 0usize;
        for ln in 1..=20u32 {
            let (sl, _) = SearchLine::from_source_line(
                ln,
                &clustered,
                &many_c,
                MAX_MATCHES_PER_LINE,
                &mut big_budget,
            );
            assert_eq!(sl.submatches.len(), MAX_MATCHES_PER_LINE);
            assert_eq!(sl.match_groups.len(), MAX_MATCHES_PER_LINE);
            for gvec in &sl.match_groups {
                total_slots += gvec.len();
                for s in gvec.iter().flatten() {
                    total_bytes += s.len();
                }
            }
        }
        assert!(total_slots <= MAX_TOTAL_CAPTURE_SLOTS, "slots exceeded budget: {total_slots}");
        assert!(total_bytes <= MAX_TOTAL_CAPTURE_BYTES, "bytes exceeded budget: {total_bytes}");

        // P1 #5: Malformed regex replacement with 50,000 unmatched `${` sequences parses and
        // previews in linear time and stays strictly bounded.
        let malformed_no_close = "${".repeat(50_000);
        let malformed_one_close = format!("{malformed_no_close}}}");
        let t0 = std::time::Instant::now();
        let p1 = regex_c.parse_replacement(&malformed_no_close);
        let (out1, _) = regex_c.preview_line_all_parsed(
            &"a ".repeat(100),
            &(0..100).collect::<Vec<_>>(),
            &p1,
            100,
        );
        let p2 = regex_c.parse_replacement(&malformed_one_close);
        let (out2, _) = regex_c.preview_line_all_parsed(
            &"a ".repeat(100),
            &(0..100).collect::<Vec<_>>(),
            &p2,
            100,
        );
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(2),
            "malformed template parsing/preview must be linear, took {:?}",
            t0.elapsed()
        );
        assert!(out1.len() <= MAX_STORED_LINE_BYTES + MAX_PREVIEW_LINE_BYTES * 4 + 16);
        assert!(out2.len() <= MAX_STORED_LINE_BYTES + MAX_PREVIEW_LINE_BYTES * 4 + 16);
    }

    #[test]
    fn restart_idempotent_undo_chained_undo_and_expired_journal_pruning() {
        // P2 #6/#8/#9/#10: Two batches BOTH touching TWO files (a.txt & b.txt),
        // exercising repeated `list_dir_names` scans, restart-idempotent Undo with
        // chained-undo propagation on `AlreadyRestored`, and expired journal-only pruning.
        let root = tempfile::tempdir().unwrap();
        let (wt, backups) = (root.path().join("wt"), root.path().join("backups"));
        fs::create_dir_all(&wt).unwrap();
        let (a, b) = (wt.join("a.txt"), wt.join("b.txt"));
        fs::write(&a, "v1 a\n").unwrap();
        fs::write(&b, "v1 b\n").unwrap();

        let r1 = run_replace(
            &wt,
            Some(&backups),
            &q("v1", false, true),
            "v2",
            &[
                file_t(&a, None, vec![line_t(1, Some("v1 a"), &[(0, (0, 2))])]),
                file_t(&b, None, vec![line_t(1, Some("v1 b"), &[(0, (0, 2))])]),
            ],
        );
        let b1 = r1.backup_id.unwrap();
        let r2 = run_replace(
            &wt,
            Some(&backups),
            &q("v2", false, true),
            "v3",
            &[
                file_t(&a, None, vec![line_t(1, Some("v2 a"), &[(0, (0, 2))])]),
                file_t(&b, None, vec![line_t(1, Some("v2 b"), &[(0, (0, 2))])]),
            ],
        );
        let b2 = r2.backup_id.unwrap();
        assert_eq!(fs::read_to_string(&a).unwrap(), "v3 a\n");
        assert_eq!(fs::read_to_string(&b).unwrap(), "v3 b\n");

        // Interrupt Undo 2 after restoring `a.txt` (before manifest persistence), then revert
        // BOTH b2's manifest AND b1's manifest to prove restart reconciles `a.txt` via
        // `AlreadyRestored` AND propagates identity for BOTH `a.txt` and `b.txt` to b1!
        let b1_manifest_path = backups.join(&b1).join("manifest.json");
        let b2_manifest_path = backups.join(&b2).join("manifest.json");
        let b1_before_u2 = fs::read(&b1_manifest_path).unwrap();
        let b2_before_u2 = fs::read(&b2_manifest_path).unwrap();
        let canon_b = fs::canonicalize(&b).unwrap();
        let u2_part = undo_replace_batch(
            &backups,
            &b2,
            &wt,
            &HashSet::from([canon_b.clone()]),
            None,
            None,
            &mut |_| {},
        );
        assert_eq!((u2_part.restored_files.len(), u2_part.skipped_files.len()), (1, 1));
        assert_eq!(fs::read_to_string(&a).unwrap(), "v2 a\n");

        // Revert b2 AND b1 manifests (keeping b2's undo_journal.jsonl) -> simulate crash right
        // after restoring `a.txt` before chained identity propagation!
        fs::write(&b1_manifest_path, &b1_before_u2).unwrap();
        fs::set_permissions(&b1_manifest_path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&b2_manifest_path, &b2_before_u2).unwrap();
        fs::set_permissions(&b2_manifest_path, fs::Permissions::from_mode(0o600)).unwrap();

        let u2_retry =
            undo_replace_batch(&backups, &b2, &wt, &HashSet::new(), None, None, &mut |_| {});
        assert!(u2_retry.skipped_files.is_empty(), "u2 retry must reconcile a.txt idempotently");
        assert_eq!(u2_retry.remaining_disk_files, 0);
        assert_eq!(fs::read_to_string(&a).unwrap(), "v2 a\n");
        assert_eq!(fs::read_to_string(&b).unwrap(), "v2 b\n");

        // Now Undo 1 must restore BOTH `a.txt` AND `b.txt` cleanly (chained Undo on 2 files)!
        let u1 = undo_replace_batch(&backups, &b1, &wt, &HashSet::new(), None, None, &mut |_| {});
        assert!(u1.skipped_files.is_empty(), "chained Undo 1 must restore both a.txt and b.txt");
        assert_eq!((u1.restored_files.len(), u1.remaining_disk_files), (2, 0));
        assert_eq!(fs::read_to_string(&a).unwrap(), "v1 a\n");
        assert_eq!(fs::read_to_string(&b).unwrap(), "v1 b\n");

        // P2 #10: Expired (> 7 days) valid journal-only batch IS pruned, fresh one survives.
        let old_id = "1700000000000-abcdef01";
        let old_dir = backups.join(old_id);
        fs::create_dir_all(&old_dir).unwrap();
        fs::set_permissions(&old_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let old_header = BatchHeader {
            id: old_id.into(),
            worktree: fs::canonicalize(&wt).unwrap().to_string_lossy().into_owned(),
            created_at_ms: 1_700_000_000_000,
            query_text: "old".into(),
            replacement: "new".into(),
            is_regex: false,
            case_sensitive: true,
        };
        let meta_path = old_dir.join("meta.json");
        fs::write(&meta_path, serde_json::to_vec(&old_header).unwrap()).unwrap();
        fs::set_permissions(&meta_path, fs::Permissions::from_mode(0o600)).unwrap();

        prune_replace_backups(&backups, None);
        assert!(!old_dir.exists(), "expired journal-only batch should be pruned");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn concurrent_xattr_update_during_swap_is_detected_and_preserved_for_replace_and_undo() {
        // Round 3 P1 #1: Adding an xattr (leaving data/mode/size/mtime unchanged) at BeforeSwap
        // must be detected on the displaced FD and rolled back for BOTH Replace and Undo!
        let root = tempfile::tempdir().unwrap();
        let (wt, backups) = (root.path().join("wt"), root.path().join("backups"));
        fs::create_dir_all(&wt).unwrap();
        let f = wt.join("tagged.txt");
        fs::write(&f, "old tag\n").unwrap();

        let attach_xattr = |path: &Path, name: &str, val: &[u8]| {
            let p_c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
            let n_c = std::ffi::CString::new(name).unwrap();
            let rc = unsafe {
                libc::setxattr(p_c.as_ptr(), n_c.as_ptr(), val.as_ptr().cast(), val.len(), 0, 0)
            };
            assert_eq!(rc, 0);
        };
        let get_xattr = |path: &Path, name: &str| -> Option<Vec<u8>> {
            let p_c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
            let n_c = std::ffi::CString::new(name).unwrap();
            let mut buf = vec![0u8; 64];
            let n = unsafe {
                libc::getxattr(p_c.as_ptr(), n_c.as_ptr(), buf.as_mut_ptr().cast(), buf.len(), 0, 0)
            };
            if n < 0 {
                None
            } else {
                buf.truncate(n as usize);
                Some(buf)
            }
        };

        // 1. Replace with concurrent Finder-tag xattr added at BeforeSwap -> rolled back & tag kept!
        let hook_r = |stage: CommitHookStage, path: &Path| {
            if stage == CommitHookStage::BeforeSwap {
                attach_xattr(path, "com.tempest.concurrent.replace", b"keep-me");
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
            before_commit_hook: None,
            commit_stage_hook: Some(&hook_r),
        };
        let s = apply_replace_with_progress(
            &[file_t(&f, None, vec![line_t(1, Some("old tag"), &[(0, (0, 3))])])],
            &opts,
            &mut |_| {},
        );
        assert!(s.replaced_files.is_empty());
        assert_eq!(s.skipped_files[0].reason, SkipReason::FileChangedSinceSearch);
        assert_eq!(fs::read_to_string(&f).unwrap(), "old tag\n");
        assert_eq!(
            get_xattr(&f, "com.tempest.concurrent.replace").as_deref(),
            Some(b"keep-me".as_slice())
        );

        // 2. Normal Replace succeeds (preserving tag), then Undo with concurrent xattr added at
        //    BeforeSwap -> Undo detects it, rolls back, and preserves the concurrent xattr!
        let s2 = run_replace(
            &wt,
            Some(&backups),
            &query,
            "new",
            &[file_t(&f, None, vec![line_t(1, Some("old tag"), &[(0, (0, 3))])])],
        );
        assert_eq!(s2.replaced_files.len(), 1);
        let batch_id = s2.backup_id.unwrap();
        let hook_u = |stage: CommitHookStage, path: &Path| {
            if stage == CommitHookStage::BeforeSwap {
                attach_xattr(path, "com.tempest.concurrent.undo", b"keep-undo-tag");
            }
        };
        let u = undo_replace_batch_inner(
            &backups,
            &batch_id,
            &wt,
            &HashSet::new(),
            None,
            None,
            &mut |_| {},
            MAX_REPLACE_FILE_BYTES,
            Some(&hook_u),
        );
        assert!(u.restored_files.is_empty());
        assert_eq!(u.skipped_files[0].reason, SkipReason::FileChangedSinceSearch);
        assert_eq!(fs::read_to_string(&f).unwrap(), "new tag\n");
        assert_eq!(
            get_xattr(&f, "com.tempest.concurrent.undo").as_deref(),
            Some(b"keep-undo-tag".as_slice())
        );

        // 3. Round 4 P1 #4: Metadata-only edit on the PUBLISHED replacement during a forced
        //    rollback (editor becomes dirty after swap) -> rollback detects the xattr edit on
        //    the published file and NEVER overwrites or unlinks it!
        let f_pub = wt.join("pub_meta.txt");
        fs::write(&f_pub, "old pub\n").unwrap();
        let abort_flag = AtomicBool::new(false);
        let hook_pub = |stage: CommitHookStage, path: &Path| {
            if stage == CommitHookStage::AfterSwapBeforeVerify {
                // Force rollback via editor abort, AND attach an xattr to the PUBLISHED file!
                abort_flag.store(true, Ordering::Relaxed);
                attach_xattr(path, "com.tempest.published.tag", b"keep-published-xattr");
            }
        };
        let abort_fn = |_: &Path| abort_flag.load(Ordering::Relaxed);
        let opts_pub = ReplaceOptions {
            worktree: &wt,
            query: &query,
            replacement: "new",
            backup_dir: Some(&backups),
            cancel: None,
            should_abort_for_editor: Some(&abort_fn),
            max_file_bytes: MAX_REPLACE_FILE_BYTES,
            before_commit_hook: None,
            commit_stage_hook: Some(&hook_pub),
        };
        let s_pub = apply_replace_with_progress(
            &[file_t(&f_pub, None, vec![line_t(1, Some("old pub"), &[(0, (0, 3))])])],
            &opts_pub,
            &mut |_| {},
        );
        assert!(s_pub.replaced_files.is_empty());
        assert_eq!(
            get_xattr(&f_pub, "com.tempest.published.tag").as_deref(),
            Some(b"keep-published-xattr".as_slice()),
            "rollback must never discard a metadata-only edit on the published replacement"
        );
        // And the displaced original retained in the batch dir must survive batch finalization!
        let retained_batch = s_pub.backup_id.expect("batch retained when conflict moved displaced");
        assert!(
            backups.join(&retained_batch).join("0.displaced").exists(),
            "retained displaced entry in all-skipped conflict batch must not be deleted"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn open_fd_writer_to_original_inode_and_crash_after_swap_never_lose_saves() {
        use std::io::Seek as _;
        use std::os::unix::fs::MetadataExt as _;

        // Round 3 P1 #2 (writer holding original FD) and P1 #3 (crash between swap and verify).
        let root = tempfile::tempdir().unwrap();
        let (wt, backups) = (root.path().join("wt"), root.path().join("backups"));
        fs::create_dir_all(&wt).unwrap();
        let query = q("old", false, true);

        // (a) Writer opens original FD BEFORE Replace, writes+fsyncs at AfterSwapBeforeVerify:
        //     must detect change on displaced inode, roll back (NOT silent Ok!), and keep writer's data!
        let f1 = wt.join("openfd1.txt");
        fs::write(&f1, "old 1\n").unwrap();
        let held_fd =
            std::sync::Mutex::new(fs::OpenOptions::new().read(true).write(true).open(&f1).unwrap());
        let hook_fd = |stage: CommitHookStage, _: &Path| {
            if stage == CommitHookStage::AfterSwapBeforeVerify {
                let mut f = held_fd.lock().unwrap();
                f.seek(std::io::SeekFrom::Start(0)).unwrap();
                f.write_all(b"HELD1\n").unwrap();
                f.sync_all().unwrap();
            }
        };
        let opts1 = ReplaceOptions {
            worktree: &wt,
            query: &query,
            replacement: "new",
            backup_dir: Some(&backups),
            cancel: None,
            should_abort_for_editor: None,
            max_file_bytes: MAX_REPLACE_FILE_BYTES,
            before_commit_hook: None,
            commit_stage_hook: Some(&hook_fd),
        };
        let s1 = apply_replace_with_progress(
            &[file_t(&f1, None, vec![line_t(1, Some("old 1"), &[(0, (0, 3))])])],
            &opts1,
            &mut |_| {},
        );
        assert!(s1.replaced_files.is_empty(), "must not return silent Ok on open-FD write");
        assert_eq!(s1.skipped_files[0].reason, SkipReason::FileChangedSinceSearch);
        assert_eq!(fs::read_to_string(&f1).unwrap(), "HELD1\n");

        // (b) Writer opens original FD BEFORE Replace; Replace completes; THEN writer flushes
        //     to its held FD: displaced inode is STILL linked in `backups/<id>/0.displaced` (nlink >= 1)!
        let f2 = wt.join("openfd2.txt");
        fs::write(&f2, "old 2\n").unwrap();
        let mut held_fd2 = fs::OpenOptions::new().read(true).write(true).open(&f2).unwrap();
        let s2 = run_replace(
            &wt,
            Some(&backups),
            &query,
            "new",
            &[file_t(&f2, None, vec![line_t(1, Some("old 2"), &[(0, (0, 3))])])],
        );
        assert_eq!(s2.replaced_files.len(), 1);
        let b2 = s2.backup_id.unwrap();
        held_fd2.seek(std::io::SeekFrom::Start(0)).unwrap();
        held_fd2.write_all(b"LATE2\n").unwrap();
        held_fd2.sync_all().unwrap();
        assert!(held_fd2.metadata().unwrap().nlink() >= 1, "displaced inode must remain linked");
        let retained = backups.join(&b2).join("0.displaced");
        assert_eq!(
            fs::read_to_string(&retained).unwrap(),
            "LATE2\n",
            "late flush on held original FD is preserved in private batch storage"
        );

        // (c) Round 4 P1 #1: Forced retention failure (simulating EXDEV across volumes) with an
        //     open write FD -> must roll back (NEVER unlink!), and late write+fsync after return
        //     lands directly on the live target file (`nlink >= 1`).
        let f_exdev = wt.join("exdev.txt");
        fs::write(&f_exdev, "old ex\n").unwrap();
        let mut held_exdev = fs::OpenOptions::new().read(true).write(true).open(&f_exdev).unwrap();
        SIMULATE_RETENTION_FAILURE.with(|flag| flag.set(true));
        let s_exdev = run_replace(
            &wt,
            Some(&backups),
            &query,
            "new",
            &[file_t(&f_exdev, None, vec![line_t(1, Some("old ex"), &[(0, (0, 3))])])],
        );
        assert!(s_exdev.replaced_files.is_empty(), "failed retention must roll back, not unlink");
        assert_eq!(s_exdev.skipped_files.len(), 1);
        held_exdev.seek(std::io::SeekFrom::Start(0)).unwrap();
        held_exdev.write_all(b"EXDEV!\n").unwrap();
        held_exdev.sync_all().unwrap();
        assert!(held_exdev.metadata().unwrap().nlink() >= 1);
        assert_eq!(fs::read_to_string(&f_exdev).unwrap(), "EXDEV!\n");

        // (d) Round 3 P1 #3 + Round 4 P1 #2: Concurrent atomic save at BeforeSwap + simulated crash
        //     immediately AFTER `RENAME_SWAP`! First Undo skips `f3` (dirty editor) and persists
        //     `manifest.json`; second (retry) Undo MUST STILL run `reconcile_interrupted_stage`
        //     and restore "CONCURRENT_SAVE_3\n" (NEVER stale "old 3\n")!
        let f3 = wt.join("crash.txt");
        fs::write(&f3, "old 3\n").unwrap();
        let hook_crash = |stage: CommitHookStage, path: &Path| {
            if stage == CommitHookStage::BeforeSwap {
                let tmp = path.with_extension("atomic");
                fs::write(&tmp, "CONCURRENT_SAVE_3\n").unwrap();
                fs::rename(&tmp, path).unwrap();
                SIMULATE_CRASH_AFTER_SWAP.with(|flag| flag.set(true));
            }
        };
        let opts3 = ReplaceOptions {
            worktree: &wt,
            query: &query,
            replacement: "new",
            backup_dir: Some(&backups),
            cancel: None,
            should_abort_for_editor: None,
            max_file_bytes: MAX_REPLACE_FILE_BYTES,
            before_commit_hook: None,
            commit_stage_hook: Some(&hook_crash),
        };
        let s3 = apply_replace_with_progress(
            &[file_t(&f3, None, vec![line_t(1, Some("old 3"), &[(0, (0, 3))])])],
            &opts3,
            &mut |_| {},
        );
        let b3 = s3.backup_id.expect("interrupted batch id kept");
        assert_eq!(fs::read_to_string(&f3).unwrap(), "new 3\n");
        assert!(!backups.join(&b3).join("manifest.json").exists());

        // First Undo skips `f3` due to dirty editor and persists `manifest.json`!
        let canon_f3 = fs::canonicalize(&f3).unwrap();
        let u3_skip = undo_replace_batch(
            &backups,
            &b3,
            &wt,
            &HashSet::from([canon_f3]),
            None,
            None,
            &mut |_| {},
        );
        assert_eq!((u3_skip.restored_files.len(), u3_skip.skipped_files.len()), (0, 1));
        assert!(backups.join(&b3).join("manifest.json").exists());

        // Retry Undo (loading completed `manifest.json`): MUST STILL reconcile `stage_dir`!
        let u3 = undo_replace_batch(&backups, &b3, &wt, &HashSet::new(), None, None, &mut |_| {});
        assert_eq!(u3.restored_files.len(), 1);
        assert!(u3.skipped_files.is_empty());
        assert_eq!(
            fs::read_to_string(&f3).unwrap(),
            "CONCURRENT_SAVE_3\n",
            "retry after manifest write must still reconcile stage_dir and restore concurrent save"
        );

        // (e) Round 4 P1 #3: Oversized (> max_file_bytes) displaced concurrent save at the crash
        //     boundary must return ConflictPreserved and refuse fallback to stale `0.orig`!
        let f4 = wt.join("crash_big.txt");
        fs::write(&f4, "old 4\n").unwrap();
        let oversized_payload = "BIG_CONCURRENT_SAVE_".repeat(10); // 200 bytes > 64-byte cap
        let payload_ref = oversized_payload.clone();
        let hook_big = |stage: CommitHookStage, path: &Path| {
            if stage == CommitHookStage::BeforeSwap {
                let tmp = path.with_extension("big");
                fs::write(&tmp, &payload_ref).unwrap();
                fs::rename(&tmp, path).unwrap();
                SIMULATE_CRASH_AFTER_SWAP.with(|flag| flag.set(true));
            }
        };
        let opts4 = ReplaceOptions {
            worktree: &wt,
            query: &query,
            replacement: "new",
            backup_dir: Some(&backups),
            cancel: None,
            should_abort_for_editor: None,
            max_file_bytes: 64,
            before_commit_hook: None,
            commit_stage_hook: Some(&hook_big),
        };
        let s4 = apply_replace_with_progress(
            &[file_t(&f4, None, vec![line_t(1, Some("old 4"), &[(0, (0, 3))])])],
            &opts4,
            &mut |_| {},
        );
        let b4 = s4.backup_id.expect("interrupted big batch id kept");
        let u4 = undo_replace_batch_inner(
            &backups,
            &b4,
            &wt,
            &HashSet::new(),
            None,
            None,
            &mut |_| {},
            64,
            None,
        );
        assert!(
            u4.restored_files.is_empty(),
            "oversized staging entry must NOT fall back to 0.orig"
        );
        match &u4.skipped_files[0].reason {
            SkipReason::ConflictPreserved(rel_stage) => {
                assert_eq!(fs::read_to_string(wt.join(rel_stage)).unwrap(), oversized_payload);
            }
            other => panic!("expected ConflictPreserved for oversized stage, got {other:?}"),
        }
    }
}
