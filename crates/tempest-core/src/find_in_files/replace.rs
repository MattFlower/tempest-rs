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
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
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
pub const MAX_PREVIEW_CAPTURE_BUDGET_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_PREVIEW_CAPTURE_SLOTS: usize = 50_000;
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
    Symlink,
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
    UnconfirmedWrite,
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
            Self::Symlink => "symlink (not modified)",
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
            Self::UnconfirmedWrite => {
                "replace outcome was not recorded — not overwritten automatically; backup kept"
            }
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

struct LinesWithEndings<'a> {
    rest: &'a str,
}

impl<'a> Iterator for LinesWithEndings<'a> {
    type Item = (&'a str, &'a str);

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        let bytes = self.rest.as_bytes();
        if let Some(idx) = bytes.iter().position(|&b| b == b'\n') {
            let cr = idx > 0 && bytes[idx - 1] == b'\r';
            let line = if cr { &self.rest[..idx - 1] } else { &self.rest[..idx] };
            let ending = if cr { "\r\n" } else { "\n" };
            self.rest = &self.rest[idx + 1..];
            Some((line, ending))
        } else {
            let line = self.rest;
            self.rest = "";
            Some((line, ""))
        }
    }
}

fn lines_with_endings(text: &str) -> LinesWithEndings<'_> {
    LinesWithEndings { rest: text }
}

fn crop_snippet_window(
    line: &str,
    range: (usize, usize),
    max_bytes: usize,
) -> (String, (usize, usize), (usize, usize), usize) {
    let fs = range.0.min(line.len());
    let fe = range.1.min(line.len()).max(fs);
    if line.len() <= max_bytes {
        return (line.to_owned(), (fs, fe), (0, line.len()), 0);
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
    (out, (s, e), (ws, we), pfx)
}

pub fn crop_snippet(
    line: &str,
    range: (usize, usize),
    max_bytes: usize,
) -> (String, (usize, usize)) {
    let (s, r, _, _) = crop_snippet_window(line, range, max_bytes);
    (s, r)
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

#[derive(Clone, Debug, PartialEq, Eq)]
enum TemplatePart<'a> {
    Literal(&'a str),
    Index(usize),
    Name(&'a str),
}

/// Linear-time parsed replacement template matching `regex::Captures::expand` syntax,
/// streamed directly into bounded output sinks without full-expansion scratch allocations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplacementTemplate<'a> {
    parts: Vec<TemplatePart<'a>>,
}

impl<'a> ReplacementTemplate<'a> {
    pub fn parse(repl: &'a str, is_regex: bool) -> Self {
        if !is_regex {
            let parts =
                if repl.is_empty() { Vec::new() } else { vec![TemplatePart::Literal(repl)] };
            return Self { parts };
        }
        let mut parts = Vec::new();
        let bytes = repl.as_bytes();
        let (mut i, mut lit_start, mut no_more_braces) = (0usize, 0usize, false);
        let is_cap_char = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        while i < bytes.len() {
            if bytes[i] != b'$' {
                i += 1;
                continue;
            }
            if i + 1 >= bytes.len() {
                break;
            }
            match bytes[i + 1] {
                b'$' => {
                    if lit_start < i {
                        parts.push(TemplatePart::Literal(&repl[lit_start..i]));
                    }
                    parts.push(TemplatePart::Literal("$"));
                    i += 2;
                    lit_start = i;
                }
                b'{' => {
                    if !no_more_braces
                        && let Some(rel) = bytes[i + 2..].iter().position(|&b| b == b'}')
                    {
                        if lit_start < i {
                            parts.push(TemplatePart::Literal(&repl[lit_start..i]));
                        }
                        let j = i + 2 + rel;
                        let name = &repl[i + 2..j];
                        parts.push(Self::name_part(name));
                        i = j + 1;
                        lit_start = i;
                    } else {
                        no_more_braces = true;
                        i += 2;
                    }
                }
                b if is_cap_char(b) => {
                    if lit_start < i {
                        parts.push(TemplatePart::Literal(&repl[lit_start..i]));
                    }
                    let mut j = i + 1;
                    while j < bytes.len() && is_cap_char(bytes[j]) {
                        j += 1;
                    }
                    parts.push(Self::name_part(&repl[i + 1..j]));
                    i = j;
                    lit_start = i;
                }
                _ => {
                    i += 1;
                }
            }
        }
        if lit_start < bytes.len() {
            parts.push(TemplatePart::Literal(&repl[lit_start..]));
        }
        Self { parts }
    }

    fn name_part(name: &'a str) -> TemplatePart<'a> {
        // Match `regex-automata`'s `usize::from_str` rule (which also accepts `${+1}`).
        if let Ok(idx) = name.parse::<usize>() {
            TemplatePart::Index(idx)
        } else {
            TemplatePart::Name(name)
        }
    }

    fn expand_into_capped<'b>(
        &self,
        lookup: &impl Fn(&TemplatePart<'a>) -> &'b str,
        out: &mut String,
        max_bytes: usize,
    ) {
        for part in &self.parts {
            if out.len() >= max_bytes {
                break;
            }
            let piece = lookup(part);
            if !piece.is_empty() {
                push_capped(out, piece, max_bytes);
            }
        }
    }

    fn expand_into_bounded(
        &self,
        caps: &regex::Captures<'_>,
        enc: TextEncoding,
        max_bytes: u64,
        out: &mut String,
        encoded: &mut u64,
    ) -> Result<(), SkipReason> {
        for part in &self.parts {
            let piece = match *part {
                TemplatePart::Literal(s) => s,
                TemplatePart::Index(idx) => caps.get(idx).map_or("", |m| m.as_str()),
                TemplatePart::Name(name) => caps.name(name).map_or("", |m| m.as_str()),
            };
            if !piece.is_empty() {
                push_bounded(out, encoded, piece, enc, max_bytes)?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OccurrencePreview {
    /// Cropped window of the original long line centered on this occurrence.
    pub snippet: String,
    /// Byte range of this occurrence inside `snippet`.
    pub match_range: (usize, usize),
    /// Byte range `[window_start, window_end)` of the original line copied into `snippet`
    /// (excluding leading/trailing `'…'`).
    pub window_range: (usize, usize),
    /// Byte length of the leading `'…'` in `snippet` (`0` or `'…'.len_utf8()`).
    pub prefix_len: usize,
    /// Bounded capture strings (`$0`, `$1`, ...) for regex queries (`None` if capture
    /// memory budget was exhausted; empty `Some(vec![])` for plain-text queries).
    pub captures: Option<Vec<Option<String>>>,
}

#[derive(Clone, Debug)]
struct CaptureBudget {
    remaining_bytes: usize,
    remaining_slots: usize,
}

impl Default for CaptureBudget {
    fn default() -> Self {
        Self {
            remaining_bytes: MAX_PREVIEW_CAPTURE_BUDGET_BYTES,
            remaining_slots: MAX_PREVIEW_CAPTURE_SLOTS,
        }
    }
}

#[derive(Clone, Debug)]
pub struct CompiledQuery {
    regex: Regex,
    is_regex: bool,
    capture_names: HashMap<String, usize>,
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
        let mut capture_names = HashMap::new();
        if query.is_regex {
            for (idx, name) in regex.capture_names().enumerate() {
                if let Some(name) = name {
                    capture_names.insert(name.to_owned(), idx);
                }
            }
        }
        Ok(Self { regex, is_regex: query.is_regex, capture_names })
    }

    pub fn parse_replacement<'a>(&self, repl: &'a str) -> ReplacementTemplate<'a> {
        ReplacementTemplate::parse(repl, self.is_regex)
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

    fn capture_bounded(
        &self,
        line: &str,
        limit: usize,
        budget: &mut CaptureBudget,
    ) -> (Vec<(usize, usize)>, Vec<OccurrencePreview>, bool) {
        let (mut subs, mut occs) = (Vec::new(), Vec::new());
        for caps in self.regex.captures_iter(line) {
            let Some(m) = caps.get(0) else { continue };
            if subs.len() >= limit {
                return (subs, occs, true);
            }
            subs.push((m.start(), m.end()));
            let (snippet, match_range, window_range, prefix_len) =
                crop_snippet_window(line, (m.start(), m.end()), MAX_PREVIEW_LINE_BYTES);
            let captures = if self.is_regex {
                let n = caps.len();
                if n <= budget.remaining_slots {
                    let mut vals = Vec::with_capacity(n);
                    let mut ok = true;
                    for i in 0..n {
                        if let Some(gm) = caps.get(i) {
                            let mut s = String::new();
                            push_capped(&mut s, gm.as_str(), MAX_PREVIEW_LINE_BYTES);
                            if s.len() > budget.remaining_bytes {
                                ok = false;
                                break;
                            }
                            budget.remaining_bytes -= s.len();
                            vals.push(Some(s));
                        } else {
                            vals.push(None);
                        }
                    }
                    if ok {
                        budget.remaining_slots -= n;
                        Some(vals)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                Some(Vec::new())
            };
            occs.push(OccurrencePreview {
                snippet,
                match_range,
                window_range,
                prefix_len,
                captures,
            });
        }
        (subs, occs, false)
    }

    /// Preview a single row on a truncated long line, applying EVERY selected
    /// occurrence visible inside that row's cropped window with its original captures.
    pub fn preview_occurrence_in_line(
        &self,
        line: &SearchLine,
        occ_idx: usize,
        is_included: impl Fn(usize) -> bool,
        template: &ReplacementTemplate<'_>,
    ) -> Option<(String, (usize, usize))> {
        let occ = line.occurrences.get(occ_idx)?;
        let (ws, we) = occ.window_range;
        let pfx = occ.prefix_len;
        let has_trailing_ellipsis = occ.snippet.len() > pfx + we.saturating_sub(ws);
        let max_out = occ.snippet.len() + MAX_PREVIEW_LINE_BYTES * 4;
        let mut after = String::with_capacity(occ.snippet.len().min(MAX_PREVIEW_LINE_BYTES * 2));
        if pfx > 0 {
            after.push('…');
        }
        let mut cursor = ws;
        let mut focus_range = None;
        for (k, &(ms, me)) in line.submatches.iter().enumerate() {
            let in_window = if ms == me { ms >= ws && ms <= we } else { me > ws && ms < we };
            if !in_window || ms < cursor {
                continue;
            }
            let pre_s = pfx + (cursor - ws);
            let pre_e = pfx + (ms - ws);
            if pre_e <= occ.snippet.len() {
                push_capped(&mut after, &occ.snippet[pre_s..pre_e], max_out);
            }
            let out_start = after.len();
            let replace_this = is_included(k) && (me <= we || k == occ_idx);
            if replace_this {
                let caps = line.occurrences.get(k)?.captures.as_deref()?;
                let cap = (out_start + MAX_PREVIEW_LINE_BYTES).min(max_out);
                template.expand_into_capped(
                    &|part| match *part {
                        TemplatePart::Literal(s) => s,
                        TemplatePart::Index(idx) => {
                            caps.get(idx).and_then(|v| v.as_deref()).unwrap_or("")
                        }
                        TemplatePart::Name(name) => self
                            .capture_names
                            .get(name)
                            .and_then(|&idx| caps.get(idx))
                            .and_then(|v| v.as_deref())
                            .unwrap_or(""),
                    },
                    &mut after,
                    cap,
                );
            } else {
                let seg_s = pfx + (ms - ws);
                let seg_e = pfx + (me.min(we) - ws);
                if seg_e <= occ.snippet.len() {
                    push_capped(&mut after, &occ.snippet[seg_s..seg_e], max_out);
                }
            }
            if k == occ_idx {
                focus_range = Some((out_start, after.len()));
            }
            cursor = me.min(we);
        }
        if cursor < we {
            let tail_s = pfx + (cursor - ws);
            let tail_e = pfx + (we - ws);
            if tail_e <= occ.snippet.len() {
                push_capped(&mut after, &occ.snippet[tail_s..tail_e], max_out);
            }
        }
        if has_trailing_ellipsis {
            push_capped(&mut after, "…", max_out);
        }
        Some((after, focus_range.unwrap_or(occ.match_range)))
    }

    pub fn preview_line_all(
        &self,
        line: &str,
        selected: &[usize],
        template: &ReplacementTemplate<'_>,
        max_matches: usize,
    ) -> (String, Vec<MatchRangePair>) {
        let max_out = line.len().min(MAX_STORED_LINE_BYTES) + MAX_PREVIEW_LINE_BYTES * 4;
        let mut after = String::with_capacity(line.len().min(MAX_PREVIEW_LINE_BYTES * 2));
        let (mut ranges, mut cursor, mut sp) = (Vec::new(), 0, 0);
        for (idx, caps) in self.regex.captures_iter(line).take(max_matches).enumerate() {
            let Some(m) = caps.get(0) else { continue };
            push_capped(&mut after, &line[cursor..m.start()], max_out);
            let out_start = after.len();
            while sp < selected.len() && selected[sp] < idx {
                sp += 1;
            }
            if sp < selected.len() && selected[sp] == idx {
                let cap = (out_start + MAX_PREVIEW_LINE_BYTES).min(max_out);
                template.expand_into_capped(
                    &|part| match *part {
                        TemplatePart::Literal(s) => s,
                        TemplatePart::Index(i) => caps.get(i).map_or("", |g| g.as_str()),
                        TemplatePart::Name(n) => caps.name(n).map_or("", |g| g.as_str()),
                    },
                    &mut after,
                    cap,
                );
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
        template: &ReplacementTemplate<'_>,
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
        let (mut cursor, mut replaced) = (0, 0);
        for (idx, c) in caps.iter().enumerate() {
            let Some(m) = c.get(0) else { continue };
            push_bounded(out, encoded, &line[cursor..m.start()], enc, max_bytes)?;
            if map.contains_key(&idx) {
                template.expand_into_bounded(c, enc, max_bytes, out, encoded)?;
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
    /// Populated when `line_truncated` is true: one bounded preview window and
    /// bounded capture vector per occurrence in `submatches`.
    pub occurrences: Vec<OccurrencePreview>,
}

impl SearchLine {
    fn from_untruncated(line_number: u32, full: &str, mut subs: Vec<(usize, usize)>) -> Self {
        subs.truncate(MAX_MATCHES_PER_LINE);
        let line_truncated = full.len() > MAX_STORED_LINE_BYTES;
        let first = subs.first().copied().unwrap_or((0, 0));
        let line_text = if line_truncated {
            crop_snippet(full, first, MAX_STORED_LINE_BYTES).0
        } else {
            full.to_owned()
        };
        Self { line_number, line_text, line_truncated, submatches: subs, occurrences: Vec::new() }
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

impl SearchWithSnapshots {
    /// Matches found where this machine cannot read the files (a folder on
    /// a host), grouped by file under `root` for the panel. No file was
    /// read, so there is no snapshot to replace against.
    pub fn from_matches(result: SearchResult, root: &str) -> SearchWithSnapshots {
        let mut by_file: BTreeMap<String, Vec<SearchLine>> = BTreeMap::new();
        for found in result.matches {
            by_file.entry(found.file_path).or_default().push(SearchLine::from_untruncated(
                found.line_number,
                &found.line_text,
                found.submatches,
            ));
        }
        let files = by_file
            .into_iter()
            .map(|(file_path, lines)| FileSearchGroup {
                relative_path: file_path
                    .strip_prefix(root)
                    .map(|below| below.trim_start_matches('/'))
                    .unwrap_or(&file_path)
                    .to_owned(),
                file_path,
                canonical_path: None,
                sha256: None,
                is_unsaved_buffer: false,
                skip_reason: None,
                lines,
                hit_file_limit: false,
            })
            .collect();
        SearchWithSnapshots {
            result: SearchResult {
                matches: Vec::new(),
                truncated: result.truncated,
                oversized_files: Vec::new(),
                error: result.error,
            },
            files,
        }
    }
}

fn scan_lines<'a>(
    items: impl Iterator<Item = (u32, &'a str)>,
    compiled: &CompiledQuery,
    capture_budget: &mut CaptureBudget,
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
        let limit = MAX_MATCHES_PER_LINE.min(rem);
        let (subs, occurrences, lt, line_truncated, line_text) =
            if text.len() > MAX_STORED_LINE_BYTES {
                let (subs, occs, lt) = compiled.capture_bounded(text, limit, capture_budget);
                let lt_text = occs.first().map(|o| o.snippet.clone()).unwrap_or_default();
                (subs, occs, lt, true, lt_text)
            } else {
                let (subs, lt) = compiled.find_bounded(text, limit);
                (subs, Vec::new(), lt, false, text.to_owned())
            };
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
        lines.push(SearchLine {
            line_number: ln,
            line_text,
            line_truncated,
            submatches: subs,
            occurrences,
        });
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
    let oversized_set: HashSet<String> = raw.oversized_files.into_iter().collect();
    for path in &oversized_set {
        by_file.entry(path.clone()).or_default();
    }
    let (mut groups, mut seen_canon) = (Vec::new(), HashSet::new());
    let (mut total_lines, mut total_occ, mut truncated) = (0usize, 0usize, raw.truncated);
    let mut capture_budget = CaptureBudget::default();
    let skipped = |file_path, canonical_path, relative_path, sha256, reason, rg: &[Match]| {
        let lines = rg
            .iter()
            .map(|m| {
                SearchLine::from_untruncated(m.line_number, &m.line_text, m.submatches.clone())
            })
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
        let iter = lines_with_endings(text).enumerate().map(|(i, (t, _))| ((i + 1) as u32, t));
        let (lines, hit) = scan_lines(
            iter,
            &compiled,
            &mut capture_budget,
            &mut total_lines,
            &mut total_occ,
            &mut truncated,
        );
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
        let scan_all_lines = oversized_set.contains(&file_path);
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
        let (lines, hit_s) = if scan_all_lines {
            let iter =
                lines_with_endings(&decoded).enumerate().map(|(i, (t, _))| ((i + 1) as u32, t));
            scan_lines(
                iter,
                &compiled,
                &mut capture_budget,
                &mut total_lines,
                &mut total_occ,
                &mut truncated,
            )
        } else {
            let wanted_lns: HashSet<u32> = rg_lines.iter().map(|l| l.line_number).collect();
            let max_ln = wanted_lns.iter().copied().max().unwrap_or(0) as usize;
            let iter =
                lines_with_endings(&decoded).enumerate().take(max_ln).filter_map(|(i, (t, _))| {
                    let ln = (i + 1) as u32;
                    wanted_lns.contains(&ln).then_some((ln, t))
                });
            scan_lines(
                iter,
                &compiled,
                &mut capture_budget,
                &mut total_lines,
                &mut total_occ,
                &mut truncated,
            )
        };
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
        result: SearchResult {
            matches: Vec::new(),
            truncated,
            oversized_files: Vec::new(),
            error: None,
        },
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
    #[cfg(test)]
    pub after_journal_before_write_hook: Option<&'a dyn Fn(&Path)>,
    #[cfg(test)]
    pub fail_journal_write_at: Option<usize>,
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
    let template = compiled.parse_replacement(repl);
    replace_decoded_bounded(
        text,
        &compiled,
        &template,
        targets,
        TextEncoding::Utf8,
        MAX_REPLACE_FILE_BYTES,
    )
}

fn replace_decoded_bounded(
    text: &str,
    compiled: &CompiledQuery,
    template: &ReplacementTemplate<'_>,
    targets: &[LineReplaceTarget],
    enc: TextEncoding,
    max_bytes: u64,
) -> Result<(String, usize), SkipReason> {
    type LineEntry<'a> = (Option<&'a str>, Vec<(usize, (usize, usize))>);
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
    let mut encoded: u64 = match enc {
        TextEncoding::Utf8 => 0,
        TextEncoding::Utf8Bom => 3,
        TextEncoding::Utf16Le | TextEncoding::Utf16Be => 2,
    };
    if encoded > max_bytes {
        return Err(SkipReason::TooLarge);
    }
    let (mut out, mut total, mut matched_lines) =
        (String::with_capacity(text.len().min(max_bytes as usize)), 0, 0usize);
    for (idx, (txt, ending)) in lines_with_endings(text).enumerate() {
        let ln = (idx + 1) as u32;
        if let Some((exp, subs)) = by_line.get(&ln) {
            if exp.is_some_and(|e| txt != e) {
                return Err(SkipReason::FileChangedSinceSearch);
            }
            total += compiled.replace_line_into(
                txt,
                subs,
                template,
                enc,
                max_bytes,
                &mut out,
                &mut encoded,
            )?;
            matched_lines += 1;
        } else {
            push_bounded(&mut out, &mut encoded, txt, enc, max_bytes)?;
        }
        push_bounded(&mut out, &mut encoded, ending, enc, max_bytes)?;
    }
    if matched_lines != by_line.len() {
        return Err(SkipReason::MatchNoLongerPresent);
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
    /// True when the journal recorded a write attempt (`File`) without a matching
    /// `Outcome` (crash or journal I/O error). Undo surfaces this as a conflict
    /// instead of overwriting potentially independent edits.
    #[serde(skip)]
    pub unconfirmed: bool,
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
    Outcome { relative_path: String, applied: bool },
    ReplaceComplete,
    Restored { relative_path: String },
    Done { restored_at_ms: u64 },
}

#[derive(Default)]
struct BatchLeaseState {
    active: usize,
    pruning: bool,
}

fn batch_leases() -> &'static Mutex<HashMap<PathBuf, BatchLeaseState>> {
    static LEASES: OnceLock<Mutex<HashMap<PathBuf, BatchLeaseState>>> = OnceLock::new();
    LEASES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lease_key(dir: &Path) -> PathBuf {
    fs::canonicalize(dir).unwrap_or_else(|_| {
        dir.parent()
            .and_then(|p| fs::canonicalize(p).ok())
            .zip(dir.file_name())
            .map(|(p, n)| p.join(n))
            .unwrap_or_else(|| dir.to_path_buf())
    })
}

struct BatchUseGuard(PathBuf);

impl BatchUseGuard {
    fn try_acquire(dir: &Path) -> Option<Self> {
        let key = lease_key(dir);
        let mut map = batch_leases().lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(key.clone()).or_default();
        if entry.pruning {
            return None;
        }
        entry.active += 1;
        Some(Self(key))
    }
}

impl Drop for BatchUseGuard {
    fn drop(&mut self) {
        let mut map = batch_leases().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(&self.0) {
            entry.active = entry.active.saturating_sub(1);
            if entry.active == 0 && !entry.pruning {
                map.remove(&self.0);
            }
        }
    }
}

struct BatchPruneGuard(PathBuf);

impl BatchPruneGuard {
    fn try_acquire(dir: &Path) -> Option<Self> {
        let key = lease_key(dir);
        let mut map = batch_leases().lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(key.clone()).or_default();
        if entry.active > 0 || entry.pruning {
            return None;
        }
        entry.pruning = true;
        Some(Self(key))
    }
}

impl Drop for BatchPruneGuard {
    fn drop(&mut self) {
        let mut map = batch_leases().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(&self.0) {
            entry.pruning = false;
            if entry.active == 0 {
                map.remove(&self.0);
            }
        }
    }
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let f = fs::File::open(dir)?;
        if let Err(err) = f.sync_all()
            && !matches!(err.raw_os_error(), Some(libc::EINVAL | libc::ENOTSUP))
        {
            return Err(err);
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Append one newline-terminated JSON event to `batch.jsonl`. Repairs any
/// incomplete trailing line left by a prior crash before appending, and
/// truncates back to the pre-append length if writing or syncing fails.
fn append_batch_event(batch_dir: &Path, event: &BatchEvent) -> io::Result<()> {
    append_batch_event_inner(batch_dir, event, false)
}

fn append_batch_event_inner(
    batch_dir: &Path,
    event: &BatchEvent,
    inject_short_write: bool,
) -> io::Result<()> {
    let mut line = serde_json::to_vec(event).map_err(io::Error::other)?;
    line.push(b'\n');
    let path = batch_dir.join("batch.jsonl");
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut file = opts.open(&path)?;
    let mut base_len = file.metadata()?.len();
    if base_len > 0 {
        let mut last = [0u8; 1];
        file.seek(SeekFrom::Start(base_len - 1))?;
        file.read_exact(&mut last)?;
        if last[0] != b'\n' {
            // Scan backward in fixed 4 KiB blocks only when recovering a torn tail.
            let mut pos = base_len;
            let mut clean_len = 0u64;
            let mut buf = [0u8; 4096];
            while pos > 0 {
                let take = pos.min(buf.len() as u64) as usize;
                pos -= take as u64;
                file.seek(SeekFrom::Start(pos))?;
                file.read_exact(&mut buf[..take])?;
                if let Some(rel) = buf[..take].iter().rposition(|&b| b == b'\n') {
                    clean_len = pos + (rel as u64) + 1;
                    break;
                }
            }
            file.set_len(clean_len)?;
            file.sync_all()?;
            base_len = clean_len;
        }
    }
    file.seek(SeekFrom::Start(base_len))?;
    let write_res = if inject_short_write {
        let partial = (line.len() / 2).max(1);
        file.write_all(&line[..partial]).and_then(|()| Err(io::Error::other("short journal write")))
    } else {
        file.write_all(&line).and_then(|()| file.sync_all())
    };
    if let Err(err) = write_res {
        let _ = file.set_len(base_len);
        let _ = file.sync_all();
        return Err(err);
    }
    drop(file);
    sync_dir(batch_dir)
}

fn load_batch(batch_dir: &Path, expected_id: &str) -> Result<ReplaceBackupManifest, String> {
    let bytes = read_private_file(&batch_dir.join("batch.jsonl"), MAX_REPLACE_FILE_BYTES)?
        .ok_or_else(|| "undo batch journal missing".to_owned())?;
    let ends_with_nl = bytes.ends_with(b"\n");
    let raw_lines: Vec<&[u8]> = bytes.split(|&b| b == b'\n').collect();
    let last_idx = raw_lines.len().saturating_sub(1);
    let mut manifest = None;
    let mut by_rel: BTreeMap<String, ReplaceBackupFile> = BTreeMap::new();
    let mut outcomes: HashMap<String, bool> = HashMap::new();
    let mut replace_complete = false;
    for (idx, line) in raw_lines.iter().enumerate() {
        if line.is_empty() {
            continue;
        }
        let ev = match serde_json::from_slice::<BatchEvent>(line) {
            Ok(ev) => ev,
            Err(_) if idx == last_idx && !ends_with_nl => {
                // Allow a torn trailing record left without a newline by a crash.
                break;
            }
            Err(err) => {
                return Err(format!(
                    "undo batch journal contains a corrupt record at line {}: {err}",
                    idx + 1
                ));
            }
        };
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
            BatchEvent::Outcome { relative_path, applied } => {
                outcomes.insert(relative_path, applied);
            }
            BatchEvent::ReplaceComplete => {
                replace_complete = true;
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
    m.files = by_rel
        .into_iter()
        .filter_map(|(rel, mut f)| match outcomes.get(&rel) {
            Some(true) => {
                f.unconfirmed = false;
                Some(f)
            }
            Some(false) => None,
            None if replace_complete => None,
            None => {
                f.unconfirmed = true;
                Some(f)
            }
        })
        .collect();
    m.total_matches = m.files.iter().map(|f| f.matches_replaced).sum();
    Ok(m)
}

struct ActiveBackup<'a> {
    batch_dir: PathBuf,
    header_event: &'a BatchEvent,
    started: bool,
    next_blob_idx: usize,
    written_files: usize,
    journal_writes: usize,
    #[cfg(test)]
    fail_journal_write_at: Option<usize>,
}

impl ActiveBackup<'_> {
    fn append(&mut self, event: &BatchEvent) -> io::Result<()> {
        let write_idx = self.journal_writes;
        self.journal_writes += 1;
        #[cfg(test)]
        let inject = self.fail_journal_write_at == Some(write_idx);
        #[cfg(not(test))]
        let inject = false;
        let _ = write_idx;
        append_batch_event_inner(&self.batch_dir, event, inject)
    }

    /// Persist and fsync the `.orig` backup blob without yet journaling a write attempt.
    /// If final validation fails, this blob is removed and Undo never sees the skipped file.
    fn stage_blob(&mut self, orig: &[u8]) -> Result<String, String> {
        if !self.started {
            ensure_private_dir(&self.batch_dir, true)?;
            if let Some(root) = self.batch_dir.parent() {
                sync_dir(root).map_err(|e| e.to_string())?;
            }
            self.append(self.header_event).map_err(|e| e.to_string())?;
            self.started = true;
        }
        let blob = format!("{}.orig", self.next_blob_idx);
        self.next_blob_idx += 1;
        write_private_file(&self.batch_dir.join(&blob), orig).map_err(|e| e.to_string())?;
        Ok(blob)
    }

    fn discard_staged_blob(&self, blob: &str) {
        let _ = fs::remove_file(self.batch_dir.join(blob));
    }

    /// Durably record that final validation passed and we are about to call `replace_file`.
    fn record_write_attempt(&mut self, file: ReplaceBackupFile) -> Result<(), String> {
        self.append(&BatchEvent::File { file }).map_err(|e| e.to_string())
    }

    fn record_outcome(&mut self, relative_path: &str, applied: bool) -> Result<(), String> {
        self.append(&BatchEvent::Outcome { relative_path: relative_path.to_owned(), applied })
            .map_err(|e| e.to_string())
    }
}

enum DiskStep {
    Noop,
    Replaced { file: ReplacedFile, journal_err: Option<String> },
    Skipped { reason: SkipReason, journal_err: Option<String> },
    JournalAborted(String),
}

#[allow(clippy::too_many_arguments)]
fn replace_one_disk_file(
    target: &FileReplaceTarget,
    canon: PathBuf,
    canon_wt: &Path,
    rel_path: &Path,
    rel_str: &str,
    compiled: &CompiledQuery,
    template: &ReplacementTemplate<'_>,
    options: &ReplaceOptions<'_>,
    backup: &mut Option<ActiveBackup<'_>>,
) -> DiskStep {
    let abort = || options.should_abort_for_editor.is_some_and(|f| f(&canon));
    if abort() {
        return DiskStep::Skipped { reason: SkipReason::EditorBecameDirty, journal_err: None };
    }
    let orig = match read_regular_file_bounded(&canon, options.max_file_bytes) {
        Ok(b) => b,
        Err(reason) => return DiskStep::Skipped { reason, journal_err: None },
    };
    let before_sha = sha256_hex(&orig);
    if target.expected_sha256.as_ref().is_some_and(|e| e != &before_sha) {
        return DiskStep::Skipped { reason: SkipReason::FileChangedSinceSearch, journal_err: None };
    }
    let (decoded, enc) = match decode_text(&orig) {
        Ok(p) => p,
        Err(reason) => return DiskStep::Skipped { reason, journal_err: None },
    };
    let (new_text, count) = match replace_decoded_bounded(
        &decoded,
        compiled,
        template,
        &target.lines,
        enc,
        options.max_file_bytes,
    ) {
        Ok(p) => p,
        Err(reason) => return DiskStep::Skipped { reason, journal_err: None },
    };
    if count == 0 {
        return DiskStep::Noop;
    }
    let new_bytes = encode_text(&new_text, enc);
    if new_bytes.len() as u64 > options.max_file_bytes {
        return DiskStep::Skipped { reason: SkipReason::TooLarge, journal_err: None };
    }
    let after_sha = sha256_hex(&new_bytes);
    if abort() {
        return DiskStep::Skipped { reason: SkipReason::EditorBecameDirty, journal_err: None };
    }

    // Stage the `.orig` blob on disk before final validation, without yet journaling a
    // write attempt so any file skipped at final validation never enters the Undo journal.
    let staged_blob = if let Some(bk) = backup.as_mut() {
        match bk.stage_blob(&orig) {
            Ok(blob) => Some(blob),
            Err(err) => {
                return DiskStep::JournalAborted(format!("Failed to write undo backup: {err}"));
            }
        }
    } else {
        None
    };

    let skip_before_attempt = |reason: SkipReason,
                               backup: &Option<ActiveBackup<'_>>,
                               blob: &Option<String>|
     -> DiskStep {
        if let (Some(bk), Some(b)) = (backup.as_ref(), blob.as_deref()) {
            bk.discard_staged_blob(b);
        }
        DiskStep::Skipped { reason, journal_err: None }
    };

    let revalidate = || -> Result<(), SkipReason> {
        if abort() {
            return Err(SkipReason::EditorBecameDirty);
        }
        let (rc, rr) = resolve_contained_path(options.worktree, canon_wt, &target.file_path)?;
        if rc != canon || rr != rel_path {
            return Err(SkipReason::FileChangedSinceSearch);
        }
        match read_regular_file_bounded(&canon, options.max_file_bytes)? {
            latest if latest == orig => Ok(()),
            _ => Err(SkipReason::FileChangedSinceSearch),
        }
    };

    #[cfg(test)]
    if let Some(hook) = options.before_write_hook {
        hook(&canon);
    }

    if let Err(reason) = revalidate() {
        return skip_before_attempt(reason, backup, &staged_blob);
    }

    // Final validation passed: durably journal the write attempt before invoking `replace_file`.
    if let (Some(bk), Some(blob)) = (backup.as_mut(), staged_blob) {
        let rec = ReplaceBackupFile {
            relative_path: rel_str.to_owned(),
            backup_blob: blob.clone(),
            original_sha256: before_sha,
            after_sha256: after_sha,
            matches_replaced: count,
            unconfirmed: false,
        };
        if let Err(err) = bk.record_write_attempt(rec) {
            bk.discard_staged_blob(&blob);
            return DiskStep::JournalAborted(format!("Failed to write undo backup journal: {err}"));
        }
    }

    #[cfg(test)]
    if let Some(hook) = options.after_journal_before_write_hook {
        hook(&canon);
    }

    let fail_after_attempt = |reason: SkipReason, backup: &mut Option<ActiveBackup<'_>>| {
        let journal_err = backup.as_mut().and_then(|bk| {
            bk.record_outcome(rel_str, false)
                .err()
                .map(|e| format!("Failed to update undo backup journal: {e}"))
        });
        DiskStep::Skipped { reason, journal_err }
    };

    // Revalidate again after the durable journal fsync, immediately before calling `replace_file`,
    // so an editor save or dirty edit that landed during journal/dir fsync is never overwritten.
    if let Err(reason) = revalidate() {
        return fail_after_attempt(reason, backup);
    }

    if let Err(err) = replace_file(&canon, &new_bytes) {
        return fail_after_attempt(map_write_error(err), backup);
    }
    let mut journal_err = None;
    if let Some(bk) = backup.as_mut() {
        bk.written_files += 1;
        if let Err(e) = bk.record_outcome(rel_str, true) {
            journal_err = Some(format!("Failed to update undo backup journal: {e}"));
        }
    }
    DiskStep::Replaced {
        file: ReplacedFile {
            file_path: target.file_path.clone(),
            canonical_path: canon,
            relative_path: rel_str.to_owned(),
            matches_replaced: count,
        },
        journal_err,
    }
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
    let template = compiled.parse_replacement(options.replacement);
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
    let _batch_lease =
        options.backup_dir.and_then(|dir| BatchUseGuard::try_acquire(&dir.join(&batch_id)));
    let mut active_backup = options.backup_dir.map(|dir| ActiveBackup {
        batch_dir: dir.join(&batch_id),
        header_event: &header,
        started: false,
        next_blob_idx: 0,
        written_files: 0,
        journal_writes: 0,
        #[cfg(test)]
        fail_journal_write_at: options.fail_journal_write_at,
    });

    let total_files = targets.len();
    let mut processed = 0usize;
    let mut journal_failed = false;
    for (idx, target) in targets.iter().enumerate() {
        if options.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            summary.cancelled = true;
            break;
        }
        let rel_fb = relative_display(&target.file_path, options.worktree, &canon_wt);
        on_progress(ReplaceProgress { done_files: idx, total_files, current_file: rel_fb.clone() });
        processed = idx + 1;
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
            &template,
            options,
            &mut active_backup,
        ) {
            DiskStep::Noop => {}
            DiskStep::Replaced { file, journal_err } => {
                summary.total_matches_replaced += file.matches_replaced;
                summary.replaced_files.push(file);
                if let Some(err) = journal_err {
                    summary.error = Some(err);
                    journal_failed = true;
                    break;
                }
            }
            DiskStep::Skipped { reason, journal_err } => {
                summary.skipped_files.push(skip(rel_str, reason));
                if let Some(err) = journal_err {
                    summary.error = Some(err);
                    journal_failed = true;
                    break;
                }
            }
            DiskStep::JournalAborted(err) => {
                summary.error = Some(err);
                journal_failed = true;
                break;
            }
        }
    }
    on_progress(ReplaceProgress {
        done_files: if summary.cancelled || journal_failed { processed } else { total_files },
        total_files,
        current_file: String::new(),
    });

    if let (Some(backup_root), Some(mut bk)) = (options.backup_dir, active_backup)
        && bk.started
    {
        if bk.written_files == 0 {
            let _ = fs::remove_dir_all(&bk.batch_dir);
        } else {
            if !journal_failed && let Err(e) = bk.append(&BatchEvent::ReplaceComplete) {
                summary.error = Some(format!("Failed to finalize undo backup journal: {e}"));
            }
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
            && let Some(_guard) = BatchUseGuard::try_acquire(&bdir)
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

fn resolve_undo_target(
    worktree: &Path,
    canon_wt: &Path,
    rel: &Path,
) -> Result<PathBuf, SkipReason> {
    let target_path = worktree.join(rel);
    let (canon, resolved_rel) =
        resolve_contained_path(worktree, canon_wt, &target_path).map_err(|r| match r {
            SkipReason::FileChangedSinceSearch => SkipReason::ChangedSinceReplace,
            other => other,
        })?;
    if resolved_rel != rel {
        return Err(SkipReason::OutsideWorktree);
    }
    Ok(canon)
}

#[allow(clippy::too_many_arguments)]
fn undo_one_disk_file(
    file: &ReplaceBackupFile,
    batch_dir: &Path,
    worktree: &Path,
    canon_wt: &Path,
    dirty_paths: &HashSet<PathBuf>,
    abort_editor: Option<&(dyn Fn(&Path) -> bool + Send + Sync)>,
    #[cfg(test)] before_write_hook: Option<&dyn Fn(&Path)>,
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
    let canon = resolve_undo_target(worktree, canon_wt, rel)?;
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
    if file.unconfirmed {
        // The journal recorded a write attempt without a confirmed Outcome(true), so
        // authorship cannot be established (e.g. crash or failed negative outcome).
        // Never overwrite automatically; keep the backup and surface the conflict.
        return Err(SkipReason::UnconfirmedWrite);
    }
    if sha != file.after_sha256 {
        return Err(SkipReason::ChangedSinceReplace);
    }
    let orig = read_private_file(&batch_dir.join(&file.backup_blob), MAX_REPLACE_FILE_BYTES)
        .ok()
        .flatten()
        .filter(|b| sha256_hex(b) == file.original_sha256)
        .ok_or(SkipReason::BackupMissingOrCorrupt)?;

    #[cfg(test)]
    if let Some(hook) = before_write_hook {
        hook(&canon);
    }

    if abort_editor.is_some_and(|f| f(&canon)) {
        return Err(SkipReason::EditorBecameDirty);
    }
    let final_canon = resolve_undo_target(worktree, canon_wt, rel)?;
    if final_canon != canon {
        return Err(SkipReason::OutsideWorktree);
    }
    if read_regular_file_bounded(&final_canon, MAX_REPLACE_FILE_BYTES)? != current {
        return Err(SkipReason::ChangedSinceReplace);
    }
    replace_file(&final_canon, &orig).map_err(map_write_error)?;
    Ok(Some(final_canon))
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
    undo_replace_batch_inner(
        backup_dir,
        batch_id,
        worktree,
        dirty_paths,
        abort_editor,
        cancel,
        on_progress,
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
    abort_editor: Option<&(dyn Fn(&Path) -> bool + Send + Sync)>,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(ReplaceProgress),
    #[cfg(test)] before_write_hook: Option<&dyn Fn(&Path)>,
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
    let Some(_lease) = BatchUseGuard::try_acquire(&batch_dir) else {
        return fail("Replace backup is no longer available".into());
    };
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
    let mut processed = 0usize;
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
        processed = idx + 1;
        match undo_one_disk_file(
            file,
            &batch_dir,
            worktree,
            &canon_wt,
            dirty_paths,
            abort_editor,
            #[cfg(test)]
            before_write_hook,
        ) {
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
        done_files: if summary.cancelled { processed } else { total_files },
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

fn try_remove_batch_dir(bdir: &Path) -> bool {
    let Some(_prune_guard) = BatchPruneGuard::try_acquire(bdir) else {
        return false;
    };
    let _ = fs::remove_dir_all(bdir);
    true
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
            try_remove_batch_dir(&bdir);
        } else {
            kept.push((m.created_at_ms, name));
        }
    }
    kept.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let keep_n = REPLACE_BACKUP_MAX_COUNT.saturating_sub(usize::from(keep_id.is_some()));
    for (_, name) in kept.into_iter().skip(keep_n) {
        try_remove_batch_dir(&backup_dir.join(&name));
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
    let current_wt = fs::canonicalize(worktree).map_err(|_| SkipReason::OutsideWorktree)?;
    if current_wt != canon_wt {
        return Err(SkipReason::OutsideWorktree);
    }
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(SkipReason::FileChangedSinceSearch);
        }
        Err(e) => return Err(SkipReason::IoError(e.to_string())),
    };
    let is_symlink = meta.file_type().is_symlink();
    let has_sym = is_symlink || has_symlink_inside(worktree, canon_wt, path);
    let canon = match fs::canonicalize(path) {
        Ok(c) => c,
        Err(e) if is_symlink && e.kind() == io::ErrorKind::NotFound => {
            return Err(SkipReason::DanglingSymlink);
        }
        Err(e) => return Err(SkipReason::IoError(e.to_string())),
    };
    let Ok(rel) = canon.strip_prefix(canon_wt).map(Path::to_path_buf) else {
        return Err(if has_sym {
            SkipReason::SymlinkOutsideWorktree
        } else {
            SkipReason::OutsideWorktree
        });
    };
    if has_sym {
        return Err(SkipReason::Symlink);
    }
    if !is_safe_relative_path(&rel) || !meta.is_file() {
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

fn write_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut file = opts.open(path)?;
    let res = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if res.is_err() {
        let _ = fs::remove_file(path);
    }
    res?;
    if let Some(parent) = path.parent() {
        sync_dir(parent)?;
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
        let lines = lines_with_endings(&decoded)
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
            after_journal_before_write_hook: None,
            fail_journal_write_at: None,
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
        let rep50 = "x".repeat(50);
        let t50 = c.parse_replacement(&rep50);
        assert_eq!(
            replace_decoded_bounded("foo foo foo", &c, &t50, &[lt], TextEncoding::Utf8, 64),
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
            after_journal_before_write_hook: None,
            fail_journal_write_at: None,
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

        let (a, b, link, internal) =
            (wt.join("a.txt"), wt.join("b.txt"), wt.join("alias.txt"), wt.join("in_link.txt"));
        fs::write(&a, "foo\n").unwrap();
        fs::write(&b, "foo\n").unwrap();
        std::os::unix::fs::symlink(&a, &link).unwrap();
        std::os::unix::fs::symlink(&a, &internal).unwrap();
        let query = q("foo", false);
        let alias_t = target_all(&link, "a.txt", &query, b"foo\n");
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&b, &link).unwrap();

        let targets = [
            dummy(out_link),
            dummy(dangling),
            dummy(outside.clone()),
            dummy(git_f),
            alias_t,
            dummy(internal),
        ];
        let s = run_rep(&wt, &query, "bar", &targets, None);
        let reasons: Vec<_> = s.skipped_files.iter().map(|x| x.reason.clone()).collect();
        assert_eq!(
            reasons,
            vec![
                SkipReason::SymlinkOutsideWorktree,
                SkipReason::DanglingSymlink,
                SkipReason::OutsideWorktree,
                SkipReason::ProtectedVcsPath,
                SkipReason::Symlink,
                SkipReason::Symlink,
            ]
        );
        assert_eq!(fs::read_to_string(&outside).unwrap(), "foo\n");
        assert_eq!(fs::read_to_string(&a).unwrap(), "foo\n");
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
                unconfirmed: false,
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

        if PathResolver::default().resolve("rg", None).is_ok() {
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
        }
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
            after_journal_before_write_hook: None,
            fail_journal_write_at: None,
        };
        assert!(apply_replace_with_progress(&t2, &co, &mut |_| {}).cancelled);
    }

    #[test]
    fn undo_skips_file_that_replace_skipped_even_when_disk_matches_after_text() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, backups) = (dir.path().join("wt"), dir.path().join("backups"));
        fs::create_dir_all(&wt).unwrap();
        let (fa, fb) = (wt.join("a.txt"), wt.join("b.txt"));
        fs::write(&fa, "foo 1\n").unwrap();
        fs::write(&fb, "foo 2\n").unwrap();
        let query = q("foo", false);
        let targets = [
            target_all(&fa, "a.txt", &query, b"foo 1\n"),
            target_all(&fb, "b.txt", &query, b"foo 2\n"),
        ];
        let fb_canon = fs::canonicalize(&fb).unwrap();
        let hook = |p: &Path| {
            if p == fb_canon {
                // Another editor independently saves the exact proposed after-text before write.
                fs::write(p, "bar 2\n").unwrap();
            }
        };
        let opts = ReplaceOptions {
            worktree: &wt,
            query: &query,
            replacement: "bar",
            backup_dir: Some(&backups),
            cancel: None,
            should_abort_for_editor: None,
            max_file_bytes: MAX_REPLACE_FILE_BYTES,
            before_write_hook: Some(&hook),
            after_journal_before_write_hook: None,
            fail_journal_write_at: None,
        };
        let s = apply_replace_with_progress(&targets, &opts, &mut |_| {});
        assert_eq!(s.replaced_files.len(), 1);
        assert_eq!(s.skipped_files.len(), 1);
        assert_eq!(s.skipped_files[0].reason, SkipReason::FileChangedSinceSearch);
        let bid = s.backup_id.unwrap();

        let u = undo_replace_batch(&backups, &bid, &wt, &HashSet::new(), None, None, &mut |_| {});
        assert_eq!(u.restored_files.len(), 1);
        assert!(u.skipped_files.is_empty());
        assert_eq!(fs::read_to_string(&fa).unwrap(), "foo 1\n");
        // B was skipped by Replace; Undo MUST NOT overwrite the independent save.
        assert_eq!(fs::read_to_string(&fb).unwrap(), "bar 2\n");

        // Now test the harder case: A succeeds (Outcome(true) persisted), B passes final
        // validation and writes File(B), then replace_file(B) fails (read-only) AND writing
        // B's negative Outcome(false) also fails (injected short write), and B independently
        // acquires the proposed after-text. Reopening and running Undo must restore A,
        // surface B as UnconfirmedWrite conflict, and NOT overwrite B.
        fs::write(&fa, "foo 1\n").unwrap();
        fs::write(&fb, "foo 2\n").unwrap();
        let targets2 = [
            target_all(&fa, "a.txt", &query, b"foo 1\n"),
            target_all(&fb, "b.txt", &query, b"foo 2\n"),
        ];
        let after_hook = |p: &Path| {
            if p == fb_canon {
                fs::set_permissions(p, fs::Permissions::from_mode(0o444)).unwrap();
            }
        };
        // Journal writes: 0=Header, 1=File(a), 2=Outcome(a,true), 3=File(b), 4=Outcome(b,false)
        let opts2 = ReplaceOptions {
            worktree: &wt,
            query: &query,
            replacement: "bar",
            backup_dir: Some(&backups),
            cancel: None,
            should_abort_for_editor: None,
            max_file_bytes: MAX_REPLACE_FILE_BYTES,
            before_write_hook: None,
            after_journal_before_write_hook: Some(&after_hook),
            fail_journal_write_at: Some(4),
        };
        let s2 = apply_replace_with_progress(&targets2, &opts2, &mut |_| {});
        assert!(s2.error.is_some());
        assert_eq!(s2.replaced_files.len(), 1);
        assert_eq!(s2.skipped_files.len(), 1);
        assert_eq!(s2.skipped_files[0].reason, SkipReason::ReadOnly);
        let bid2 = s2.backup_id.unwrap();

        // Another editor makes B writable and independently saves the proposed after-text.
        fs::set_permissions(&fb, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(&fb, "bar 2\n").unwrap();

        let u2 = undo_replace_batch(&backups, &bid2, &wt, &HashSet::new(), None, None, &mut |_| {});
        assert_eq!(u2.restored_files.len(), 1);
        assert_eq!(u2.skipped_files.len(), 1);
        assert_eq!(u2.skipped_files[0].reason, SkipReason::UnconfirmedWrite);
        assert_eq!(fs::read_to_string(&fa).unwrap(), "foo 1\n");
        assert_eq!(fs::read_to_string(&fb).unwrap(), "bar 2\n");

        // Save landing DURING journal/dir fsync (after record_write_attempt, before replace_file)
        // must be caught by the post-journal revalidation and never overwritten.
        fs::write(&fa, "foo 1\n").unwrap();
        fs::write(&fb, "foo 2\n").unwrap();
        let targets3 = [
            target_all(&fa, "a.txt", &query, b"foo 1\n"),
            target_all(&fb, "b.txt", &query, b"foo 2\n"),
        ];
        let save_during_fsync = |p: &Path| {
            if p == fb_canon {
                fs::write(p, "saved during fsync\n").unwrap();
            }
        };
        let opts3 = ReplaceOptions {
            worktree: &wt,
            query: &query,
            replacement: "bar",
            backup_dir: Some(&backups),
            cancel: None,
            should_abort_for_editor: None,
            max_file_bytes: MAX_REPLACE_FILE_BYTES,
            before_write_hook: None,
            after_journal_before_write_hook: Some(&save_during_fsync),
            fail_journal_write_at: None,
        };
        let s3 = apply_replace_with_progress(&targets3, &opts3, &mut |_| {});
        assert!(s3.error.is_none());
        assert_eq!(s3.replaced_files.len(), 1);
        assert_eq!(s3.skipped_files.len(), 1);
        assert_eq!(s3.skipped_files[0].reason, SkipReason::FileChangedSinceSearch);
        assert_eq!(fs::read_to_string(&fb).unwrap(), "saved during fsync\n");
        let bid3 = s3.backup_id.unwrap();
        let u3 = undo_replace_batch(&backups, &bid3, &wt, &HashSet::new(), None, None, &mut |_| {});
        assert_eq!(u3.restored_files.len(), 1);
        assert!(u3.skipped_files.is_empty());
        assert_eq!(fs::read_to_string(&fa).unwrap(), "foo 1\n");
        assert_eq!(fs::read_to_string(&fb).unwrap(), "saved during fsync\n");
    }

    #[test]
    fn prune_defers_deleting_batch_with_active_undo_lease() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, backups) = (dir.path().join("wt"), dir.path().join("backups"));
        fs::create_dir_all(&wt).unwrap();
        ensure_private_dir(&backups, true).unwrap();
        let (now, wt_s) =
            (now_unix_ms(), fs::canonicalize(&wt).unwrap().to_string_lossy().into_owned());
        let mut ids = Vec::new();
        for i in 0..22u64 {
            let ts = now - (22 - i) * 1000;
            let id = format!("{ts}-{i:08x}");
            let bd = backups.join(&id);
            ensure_private_dir(&bd, true).unwrap();
            let m = ReplaceBackupManifest {
                id: id.clone(),
                worktree: wt_s.clone(),
                created_at_ms: ts,
                ..Default::default()
            };
            append_batch_event(&bd, &BatchEvent::Header { manifest: m }).unwrap();
            append_batch_event(
                &bd,
                &BatchEvent::File {
                    file: ReplaceBackupFile {
                        relative_path: "a.txt".into(),
                        backup_blob: "0.orig".into(),
                        original_sha256: "x".into(),
                        after_sha256: "y".into(),
                        matches_replaced: 1,
                        unconfirmed: false,
                    },
                },
            )
            .unwrap();
            ids.push(id);
        }
        let oldest = backups.join(&ids[0]);
        let lease = BatchUseGuard::try_acquire(&oldest).unwrap();
        prune_replace_backups(&backups, Some(&ids[21]));
        assert!(oldest.exists(), "active batch must survive cross-window prune");
        drop(lease);
        prune_replace_backups(&backups, Some(&ids[21]));
        assert!(!oldest.exists(), "batch should prune once active lease drops");
    }

    #[test]
    fn undo_revalidates_parent_containment_before_final_write() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, backups, outside_dir) =
            (dir.path().join("wt"), dir.path().join("backups"), dir.path().join("outside_sub"));
        fs::create_dir_all(wt.join("sub")).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();
        let target = wt.join("sub/a.txt");
        fs::write(&target, "foo\n").unwrap();
        let query = q("foo", false);
        let t = [target_all(&target, "sub/a.txt", &query, b"foo\n")];
        let bid = run_rep(&wt, &query, "bar", &t, Some(&backups)).backup_id.unwrap();
        let outside_file = outside_dir.join("a.txt");
        fs::write(&outside_file, "bar\n").unwrap();

        let hook = |_: &Path| {
            // Replace parent directory with a symlink pointing outside the worktree after backup read.
            fs::remove_dir_all(wt.join("sub")).unwrap();
            std::os::unix::fs::symlink(&outside_dir, wt.join("sub")).unwrap();
        };
        let u = undo_replace_batch_inner(
            &backups,
            &bid,
            &wt,
            &HashSet::new(),
            None,
            None,
            &mut |_| {},
            Some(&hook),
        );
        assert!(u.restored_files.is_empty());
        assert_eq!(u.skipped_files.len(), 1);
        assert_eq!(u.skipped_files[0].reason, SkipReason::SymlinkOutsideWorktree);
        assert_eq!(fs::read_to_string(&outside_file).unwrap(), "bar\n");
    }

    #[test]
    fn long_line_per_occurrence_preview_and_selective_second_row_replace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.txt");
        let filler = "x".repeat(5_120);
        let line = format!("item1 {filler} item2\n");
        fs::write(&path, &line).unwrap();
        let query = q("item([0-9])", true);
        let compiled = CompiledQuery::compile(&query).unwrap();

        let scan_single = |c: &CompiledQuery, txt: &str| {
            let (mut tl, mut to, mut tr) = (0, 0, false);
            let mut budget = CaptureBudget::default();
            scan_lines(std::iter::once((1u32, txt)), c, &mut budget, &mut tl, &mut to, &mut tr).0
        };
        let sl = &scan_single(&compiled, line.trim_end_matches('\n'))[0];
        assert!(sl.line_truncated);
        assert_eq!(sl.submatches.len(), 2);
        assert_eq!(sl.occurrences.len(), 2);

        let tmpl = compiled.parse_replacement("[$1]");
        let (p0, r0) = compiled.preview_occurrence_in_line(sl, 0, |_| true, &tmpl).unwrap();
        let (p1, r1) = compiled.preview_occurrence_in_line(sl, 1, |_| true, &tmpl).unwrap();
        assert_eq!(&p0[r0.0..r0.1], "[1]");
        assert_eq!(&p1[r1.0..r1.1], "[2]");

        // Adjacent selected matches inside the same cropped window on a >4 KiB line must BOTH
        // be replaced in each row's after-preview.
        let adj_text = format!("item1 item2 {filler}");
        let adj_line = &scan_single(&compiled, &adj_text)[0];
        let d_tmpl = compiled.parse_replacement("$1");
        let (ap0, ar0) =
            compiled.preview_occurrence_in_line(adj_line, 0, |_| true, &d_tmpl).unwrap();
        let (ap1, ar1) =
            compiled.preview_occurrence_in_line(adj_line, 1, |_| true, &d_tmpl).unwrap();
        assert!(ap0.starts_with("1 2 "), "expected both nearby matches replaced: {ap0}");
        assert!(ap1.starts_with("1 2 "), "expected both nearby matches replaced: {ap1}");
        assert_eq!(&ap0[ar0.0..ar0.1], "1");
        assert_eq!(&ap1[ar1.0..ar1.1], "2");

        // Zero-width regex anchors `^` and `$` on a >4 KiB line must show insertions in preview.
        for (anchor, check_start) in [("^", true), ("$", false)] {
            let aq = q(anchor, true);
            let ac = CompiledQuery::compile(&aq).unwrap();
            let at = ac.parse_replacement("X");
            let al = &scan_single(&ac, &adj_text)[0];
            assert!(al.line_truncated);
            let (ap, ar) = ac.preview_occurrence_in_line(al, 0, |_| true, &at).unwrap();
            assert_eq!(&ap[ar.0..ar.1], "X", "anchor {anchor} missing insertion in preview: {ap}");
            if check_start {
                assert!(ap.starts_with("Xitem1"), "anchor ^ preview wrong: {ap}");
            } else {
                assert!(ap.ends_with("X"), "anchor $ preview wrong: {ap}");
            }
        }

        if PathResolver::default().resolve("rg", None).is_ok() {
            let found = search_with_snapshots(
                dir.path(),
                &query,
                &PathResolver::default(),
                &HashMap::new(),
                &AtomicBool::new(false),
            );
            assert_eq!(found.files.len(), 1);
            assert_eq!(found.files[0].lines[0].occurrences.len(), 2);
        }

        // Apply ONLY the second row (index 1) and verify item1 stays intact while item2 -> [2].
        let target = FileReplaceTarget {
            file_path: path.clone(),
            expected_relative_path: Some(PathBuf::from("long.txt")),
            expected_sha256: Some(sha256_hex(line.as_bytes())),
            lines: vec![LineReplaceTarget {
                line_number: 1,
                expected_line_text: None,
                submatches: vec![(1, sl.submatches[1])],
            }],
        };
        let s = run_rep(dir.path(), &query, "[$1]", &[target], None);
        assert_eq!(s.replaced_files.len(), 1);
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("item1 {filler} [2]\n"));
    }

    #[test]
    fn streaming_regex_template_bounds_memory_and_matches_regex_expand() {
        // Parity check against regex::Captures::expand across tricky syntax.
        let rq = q(r"(?P<word>[a-z]+)_(\d+)", true);
        let c = CompiledQuery::compile(&rq).unwrap();
        let caps = c.regex.captures("hello_42").unwrap();
        for pat in [
            "$0-$1-$2-${word}-${2}-${+1}-${+0}-${-1}-$$-$$1-${}-${missing}-${a-b}-$!-$1a-$99-${unclosed",
            "prefix ${word} suffix",
            "$",
            "$$$",
        ] {
            let mut expected = String::new();
            caps.expand(pat, &mut expected);
            let tmpl = c.parse_replacement(pat);
            let mut actual = String::new();
            let mut enc = 0u64;
            tmpl.expand_into_bounded(&caps, TextEncoding::Utf8, 1024, &mut actual, &mut enc)
                .unwrap();
            assert_eq!(actual, expected, "mismatch for pattern {pat:?}");
        }

        // 128 KiB capture repeated 8,192 times (~1 GiB if expanded eagerly) must fail fast
        // with TooLarge on Replace and stay bounded in Preview.
        let big = "a".repeat(128 * 1024);
        let q_big = q("(a+)", true);
        let c_big = CompiledQuery::compile(&q_big).unwrap();
        let huge_repl = "$1".repeat(8_192);
        let tmpl = c_big.parse_replacement(&huge_repl);
        let lt = LineReplaceTarget {
            line_number: 1,
            expected_line_text: None,
            submatches: vec![(0, (0, big.len()))],
        };
        assert_eq!(
            replace_decoded_bounded(
                &big,
                &c_big,
                &tmpl,
                &[lt],
                TextEncoding::Utf8,
                MAX_REPLACE_FILE_BYTES
            ),
            Err(SkipReason::TooLarge)
        );
        let (preview, _) = c_big.preview_line_all(&big, &[0], &tmpl, 10);
        assert!(preview.len() <= MAX_STORED_LINE_BYTES + MAX_PREVIEW_LINE_BYTES * 4);

        // Malformed `${` template must parse in linear time without quadratic scanning.
        let malformed = "${".repeat(50_000);
        let parsed = c_big.parse_replacement(&malformed);
        assert!(!parsed.parts.is_empty());
    }

    #[test]
    fn torn_journal_append_stops_later_writes_and_corrupt_interior_errors() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, backups) = (dir.path().join("wt"), dir.path().join("backups"));
        fs::create_dir_all(&wt).unwrap();
        let (fa, fb) = (wt.join("a.txt"), wt.join("b.txt"));
        fs::write(&fa, "foo 1\n").unwrap();
        fs::write(&fb, "foo 2\n").unwrap();
        let query = q("foo", false);
        let targets = [
            target_all(&fa, "a.txt", &query, b"foo 1\n"),
            target_all(&fb, "b.txt", &query, b"foo 2\n"),
        ];
        // Journal writes: 0 = Header, 1 = File(a), 2 = Outcome(a,true), 3 = File(b) -> fail at 3!
        let opts = ReplaceOptions {
            worktree: &wt,
            query: &query,
            replacement: "bar",
            backup_dir: Some(&backups),
            cancel: None,
            should_abort_for_editor: None,
            max_file_bytes: MAX_REPLACE_FILE_BYTES,
            before_write_hook: None,
            after_journal_before_write_hook: None,
            fail_journal_write_at: Some(3),
        };
        let s = apply_replace_with_progress(&targets, &opts, &mut |_| {});
        assert!(s.error.is_some());
        assert_eq!(s.replaced_files.len(), 1);
        assert_eq!(fs::read_to_string(&fa).unwrap(), "bar 1\n");
        assert_eq!(fs::read_to_string(&fb).unwrap(), "foo 2\n", "later target must not be written");
        let bid = s.backup_id.unwrap();

        // Simulate a torn trailing line without newline (> 4 KiB trailing junk too) and verify
        // Undo's backward-block repair cleans it and restores confirmed file A.
        let jpath = backups.join(&bid).join("batch.jsonl");
        let mut f = OpenOptions::new().append(true).open(&jpath).unwrap();
        f.write_all(b"{\"kind\":\"Outcome\",\"partial").unwrap();
        drop(f);
        let u = undo_replace_batch(&backups, &bid, &wt, &HashSet::new(), None, None, &mut |_| {});
        assert!(u.error.is_none(), "unexpected undo error: {:?}", u.error);
        assert_eq!(u.restored_files.len(), 1);
        assert_eq!(fs::read_to_string(&fa).unwrap(), "foo 1\n");

        // Corrupt interior record (terminated with newline) must fail loudly rather than skip.
        let mut raw = fs::read(&jpath).unwrap();
        let nl = raw.iter().position(|&b| b == b'\n').unwrap();
        raw.splice(nl + 1..nl + 1, b"{corrupt_interior}\n".iter().copied());
        fs::write(&jpath, raw).unwrap();
        assert!(load_batch(&backups.join(&bid), &bid).is_err());
    }

    #[test]
    fn oversized_ripgrep_event_recovers_file_and_newline_dense_iterates_lazily() {
        let dir = tempfile::tempdir().unwrap();
        let big_line_file = dir.path().join("minified.js");
        let content = format!("{}needle_token{}\n", "a".repeat(300_000), "b".repeat(300_000));
        fs::write(&big_line_file, &content).unwrap();

        // Always test oversized JSON path extraction directly (even without `rg` installed).
        let huge_json = format!(
            "{{\"type\":\"match\",\"data\":{{\"path\":{{\"text\":\"/ws/minified.js\"}},\"lines\":{{\"text\":\"{}\"}},\"line_number\":1,\"submatches\":[]}}}}\n",
            content.trim_end()
        );
        let parsed = super::super::parse_matches(&huge_json, 10);
        assert!(parsed.truncated);
        assert_eq!(parsed.oversized_files, vec!["/ws/minified.js".to_owned()]);

        if PathResolver::default().resolve("rg", None).is_ok() {
            let found = search_with_snapshots(
                dir.path(),
                &q("needle_token", false),
                &PathResolver::default(),
                &HashMap::new(),
                &AtomicBool::new(false),
            );
            assert_eq!(found.files.len(), 1);
            assert_eq!(found.files[0].relative_path, "minified.js");
            assert_eq!(found.files[0].lines[0].occurrences.len(), 1);
        }

        let dense = "\n".repeat(100_000);
        assert_eq!(lines_with_endings(&dense).count(), 100_000);
    }
}
