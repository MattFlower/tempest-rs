//! The rows of a diff between two versions of a file, for the diff
//! viewer: changed lines with a little context around them, word-level
//! marks on modified lines, aligned two-column pairing, and visual tab
//! expansion.

use std::collections::HashMap;
use std::ops::Range;

use similar::{ChangeTag, TextDiff};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    Context,
    Added,
    Removed,
    /// Unchanged lines left out between two groups of changes, or a patch
    /// annotation such as `\ No newline at end of file`.
    Gap,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub kind: RowKind,
    /// The line's number in the original and in the modified text, from 1.
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    /// The line without its line ending. For a gap, how many lines it hides.
    pub text: String,
    /// Changed byte ranges within `text` when this line replaces, or is
    /// replaced by, a similar line on the other side. Sorted and disjoint,
    /// aligned to extended grapheme boundaries.
    pub marks: Vec<Range<usize>>,
}

/// How many unchanged lines are shown around each change.
pub const CONTEXT: usize = 3;

/// Visual tab stop width (matching Monaco and standard code views).
pub const TAB_WIDTH: usize = 4;

/// Maximum visual columns rendered per diff row so minified megabyte lines
/// stay bounded during layout and shaping.
pub const MAX_DISPLAY_COLS: usize = 2000;

/// Lines longer than this (in bytes) skip inline word diffing so minified
/// files do not slow down the diff viewer.
const MAX_WORD_DIFF_BYTES: usize = 4096;

/// Lines with more tokens than this skip inline word diffing so pathological
/// punctuation-heavy lines cannot trigger worst-case Myers diffs.
const MAX_WORD_DIFF_TOKENS: usize = 256;

/// Maximum `(removed * added)` pairs to match with dynamic programming; larger
/// blocks fall back to zipping by position.
const MAX_PAIR_DP: usize = 256;

/// Shared token-product work budget across a single `mark_words` pass.
/// Once spent, remaining lines keep their whole-line tint.
const MAX_DIFF_WORK: usize = 200_000;

/// The diff as one column: removed lines, then the lines that replace them.
pub fn unified(original: &str, modified: &str, context: usize) -> Vec<Row> {
    let diff = TextDiff::from_lines(original, modified);
    let mut rows = Vec::new();
    // Where the previous group ended, in the original's lines.
    let mut reached = 0;
    let gap = |hidden: usize| Row {
        kind: RowKind::Gap,
        old_line: None,
        new_line: None,
        text: format!("{hidden} unchanged line{}", if hidden == 1 { "" } else { "s" }),
        marks: Vec::new(),
    };
    for group in diff.grouped_ops(context) {
        let Some(first) = group.first() else {
            continue;
        };
        let start = first.old_range().start;
        if start > reached {
            rows.push(gap(start - reached));
        }
        for op in &group {
            for change in diff.iter_changes(op) {
                let kind = match change.tag() {
                    ChangeTag::Equal => RowKind::Context,
                    ChangeTag::Insert => RowKind::Added,
                    ChangeTag::Delete => RowKind::Removed,
                };
                let text = change.value();
                let text = text.strip_suffix('\n').unwrap_or(text);
                rows.push(Row {
                    kind,
                    old_line: change.old_index().map(|index| index + 1),
                    new_line: change.new_index().map(|index| index + 1),
                    text: text.strip_suffix('\r').unwrap_or(text).to_owned(),
                    marks: Vec::new(),
                });
            }
            reached = op.old_range().end;
        }
    }
    let total = original.lines().count();
    if !rows.is_empty() && total > reached {
        rows.push(gap(total - reached));
    }
    mark_words(&mut rows);
    rows
}

/// Whether a grapheme cluster starts an identifier/word token.
fn is_word_grapheme(grapheme: &str) -> bool {
    grapheme.chars().next().is_some_and(|ch| ch.is_alphanumeric() || ch == '_')
}

fn is_ws_grapheme(grapheme: &str) -> bool {
    grapheme.chars().all(char::is_whitespace)
}

/// Split a line into extended-grapheme-safe word runs, whitespace runs, and
/// individual non-word graphemes so combining marks stay attached to their
/// base character and inline diffs pinpoint changed identifiers or symbols.
fn tokenize(line: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut iter = line.grapheme_indices(true).peekable();
    while let Some((start, grapheme)) = iter.next() {
        let mut end = start + grapheme.len();
        if is_word_grapheme(grapheme) {
            while let Some(&(_, next)) = iter.peek() {
                if !is_word_grapheme(next) {
                    break;
                }
                iter.next();
                end += next.len();
            }
        } else if is_ws_grapheme(grapheme) {
            while let Some(&(_, next)) = iter.peek() {
                if !is_ws_grapheme(next) {
                    break;
                }
                iter.next();
                end += next.len();
            }
        }
        tokens.push(&line[start..end]);
    }
    tokens
}

struct Tokenized<'a> {
    text: &'a str,
    tokens: Vec<&'a str>,
    non_ws_bytes: usize,
    /// Frequency of non-whitespace tokens for an O(T) overlap upper bound.
    counts: HashMap<&'a str, usize>,
}

fn tokenize_line(line: &str) -> Option<Tokenized<'_>> {
    if line.is_empty() || line.len() > MAX_WORD_DIFF_BYTES {
        return None;
    }
    let tokens = tokenize(line);
    if tokens.len() > MAX_WORD_DIFF_TOKENS {
        return None;
    }
    let mut non_ws_bytes = 0usize;
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for &token in &tokens {
        if !is_ws_grapheme(token) {
            non_ws_bytes += token.len();
            *counts.entry(token).or_insert(0) += 1;
        }
    }
    Some(Tokenized { text: line, tokens, non_ws_bytes, counts })
}

/// Fast O(T) upper bound on `(common_non_ws_bytes, common_word_bytes)` from
/// token multisets, used to reject unrelated pairs before running Myers diff.
fn overlap_upper_bound(old: &Tokenized<'_>, new: &Tokenized<'_>) -> (usize, usize) {
    let (smaller, larger) =
        if old.counts.len() <= new.counts.len() { (old, new) } else { (new, old) };
    let mut non_ws = 0usize;
    let mut words = 0usize;
    for (&token, &count) in &smaller.counts {
        if let Some(&other) = larger.counts.get(token) {
            let shared = count.min(other) * token.len();
            non_ws += shared;
            if is_word_grapheme(token) {
                words += shared;
            }
        }
    }
    (non_ws, words)
}

/// Decide whether two lines share enough substantive structure to show
/// word-level marks rather than falling back to the whole-line tint.
fn accepts_overlap(
    common_non_ws: usize,
    common_word_bytes: usize,
    old_non_ws: usize,
    new_non_ws: usize,
    old_islands: usize,
    new_islands: usize,
) -> bool {
    let min_non_ws = old_non_ws.min(new_non_ws);
    let max_non_ws = old_non_ws.max(new_non_ws);
    if min_non_ws == 0 {
        // Pure whitespace edits (`"  "` -> `"    "`), not empty vs code.
        return max_non_ws == 0;
    }
    if common_non_ws == 0 {
        return false;
    }
    // Reject punctuation-only matches (e.g. `a,b,c,d,e` -> five unrelated
    // identifiers matching only on commas) unless both lines are tiny
    // bracket/punctuation lines like `}` -> `};`.
    if common_word_bytes == 0 && max_non_ws > 4 {
        return false;
    }
    // Fall back to whole-line tint for heavily fragmented confetti edits.
    if (old_islands > 6 || new_islands > 6) && common_non_ws * 5 < (old_non_ws + new_non_ws) * 2 {
        return false;
    }
    if common_non_ws * 3 < min_non_ws {
        return false;
    }
    if common_non_ws * 4 >= max_non_ws {
        return true;
    }
    // Allow clean single- or double-spot edits where a long replacement value
    // or identifier is introduced beside substantive unchanged words.
    common_word_bytes >= 3 && old_islands <= 2 && new_islands <= 2
}

#[derive(Clone)]
struct WordDiff {
    old: Vec<Range<usize>>,
    new: Vec<Range<usize>>,
    score: usize,
}

/// Compute inline changed byte ranges for a pretokenized removed/added pair,
/// deducting work from `budget`. Returns `None` if the lines are unrelated,
/// identical, or the work budget is exhausted.
fn word_diff_pair(
    old: &Tokenized<'_>,
    new: &Tokenized<'_>,
    budget: &mut usize,
) -> Option<WordDiff> {
    if old.text == new.text {
        return None;
    }
    let (bound_non_ws, bound_words) = overlap_upper_bound(old, new);
    if !accepts_overlap(bound_non_ws, bound_words, old.non_ws_bytes, new.non_ws_bytes, 0, 0) {
        return None;
    }
    let cost = old.tokens.len().saturating_mul(new.tokens.len()).max(1);
    if *budget < cost {
        return None;
    }
    *budget -= cost;

    let diff = TextDiff::from_slices(&old.tokens, &new.tokens);

    let mut old_marks: Vec<Range<usize>> = Vec::new();
    let mut new_marks: Vec<Range<usize>> = Vec::new();
    let mut old_pos = 0usize;
    let mut new_pos = 0usize;
    let mut common_non_ws = 0usize;
    let mut common_word_bytes = 0usize;

    let push_range = |marks: &mut Vec<Range<usize>>, start: usize, end: usize| {
        if start == end {
            return;
        }
        match marks.last_mut() {
            Some(last) if last.end == start => last.end = end,
            _ => marks.push(start..end),
        }
    };

    for change in diff.iter_all_changes() {
        let token = change.value();
        let len = token.len();
        match change.tag() {
            ChangeTag::Equal => {
                if !is_ws_grapheme(token) {
                    common_non_ws += len;
                    if is_word_grapheme(token) {
                        common_word_bytes += len;
                    }
                }
                old_pos += len;
                new_pos += len;
            }
            ChangeTag::Delete => {
                push_range(&mut old_marks, old_pos, old_pos + len);
                old_pos += len;
            }
            ChangeTag::Insert => {
                push_range(&mut new_marks, new_pos, new_pos + len);
                new_pos += len;
            }
        }
    }

    if !accepts_overlap(
        common_non_ws,
        common_word_bytes,
        old.non_ws_bytes,
        new.non_ws_bytes,
        old_marks.len(),
        new_marks.len(),
    ) {
        return None;
    }
    let score = common_non_ws.max(1);
    Some(WordDiff { old: old_marks, new: new_marks, score })
}

/// A git `\ No newline at end of file` annotation is stored as a `Gap` row so
/// it renders like metadata, but it must not break pairing between the removed
/// and added lines immediately around it.
fn is_eof_note(row: &Row) -> bool {
    row.kind == RowKind::Gap && row.text.starts_with('\\')
}

struct ChangeBlock {
    removed: Range<usize>,
    mid_note: Option<usize>,
    added: Range<usize>,
    next_index: usize,
}

/// Scan a contiguous removed-then-added block starting at `start`, stepping
/// cleanly over an intervening `\ No newline at end of file` annotation.
fn next_change_block(rows: &[Row], start: usize) -> ChangeBlock {
    let rem_len = rows[start..].iter().take_while(|row| row.kind == RowKind::Removed).count();
    let mut cursor = start + rem_len;
    let mid_note = (rem_len > 0 && rows.get(cursor).is_some_and(is_eof_note)).then(|| {
        let idx = cursor;
        cursor += 1;
        idx
    });
    let add_start = cursor;
    let add_len = rows[add_start..].iter().take_while(|row| row.kind == RowKind::Added).count();
    let (mid_note, next_index) = if add_len == 0 && mid_note.is_some() {
        // An EOF note after pure removals (no additions following) stays where it is.
        (None, start + rem_len)
    } else {
        (mid_note, add_start + add_len)
    };
    ChangeBlock {
        removed: start..start + rem_len,
        mid_note,
        added: add_start..add_start + add_len,
        next_index,
    }
}

/// Pair removed and added lines inside a change block using monotonic
/// maximum-weight matching (or positional zipping for large blocks).
/// Returns `(rem_offset, add_offset, diff)` in strictly increasing order.
fn align_block(
    rows: &[Row],
    removed: Range<usize>,
    added: Range<usize>,
    budget: &mut usize,
) -> Vec<(usize, usize, WordDiff)> {
    let (rem_len, add_len) = (removed.len(), added.len());
    if rem_len == 0 || add_len == 0 || *budget == 0 {
        return Vec::new();
    }
    let rem_toks: Vec<Option<Tokenized<'_>>> =
        rows[removed].iter().map(|r| tokenize_line(&r.text)).collect();
    let add_toks: Vec<Option<Tokenized<'_>>> =
        rows[added].iter().map(|r| tokenize_line(&r.text)).collect();

    if rem_len * add_len > MAX_PAIR_DP {
        let mut matched = Vec::new();
        for offset in 0..rem_len.min(add_len) {
            if let (Some(old), Some(new)) = (&rem_toks[offset], &add_toks[offset])
                && let Some(pair) = word_diff_pair(old, new, budget)
            {
                matched.push((offset, offset, pair));
            }
        }
        return matched;
    }

    let mut pairs: Vec<Option<WordDiff>> = vec![None; rem_len * add_len];
    for (r, old) in rem_toks.iter().enumerate() {
        let Some(old) = old else {
            continue;
        };
        for (a, new) in add_toks.iter().enumerate() {
            let Some(new) = new else {
                continue;
            };
            pairs[r * add_len + a] = word_diff_pair(old, new, budget);
        }
    }

    let cols = add_len + 1;
    let mut dp = vec![0usize; (rem_len + 1) * cols];
    for r in (0..rem_len).rev() {
        for a in (0..add_len).rev() {
            let skip = dp[(r + 1) * cols + a].max(dp[r * cols + (a + 1)]);
            let take = pairs[r * add_len + a]
                .as_ref()
                .map_or(0, |pair| pair.score + dp[(r + 1) * cols + (a + 1)]);
            dp[r * cols + a] = skip.max(take);
        }
    }

    let mut matched = Vec::new();
    let (mut r, mut a) = (0, 0);
    while r < rem_len && a < add_len {
        let current = dp[r * cols + a];
        if let Some(pair) = &pairs[r * add_len + a]
            && current == pair.score + dp[(r + 1) * cols + (a + 1)]
        {
            let pair = pairs[r * add_len + a].take().unwrap();
            matched.push((r, a, pair));
            r += 1;
            a += 1;
        } else if dp[(r + 1) * cols + a] >= dp[r * cols + (a + 1)] {
            r += 1;
        } else {
            a += 1;
        }
    }
    matched
}

/// Populate [`Row::marks`] for every contiguous run of removed and added
/// lines in `rows`, within a bounded work budget.
pub fn mark_words(rows: &mut [Row]) {
    let mut budget = MAX_DIFF_WORK;
    mark_words_with_budget(rows, &mut budget);
}

/// Same as [`mark_words`], sharing `budget` across multiple files.
pub fn mark_words_with_budget(rows: &mut [Row], budget: &mut usize) {
    let mut index = 0;
    while index < rows.len() {
        if rows[index].kind != RowKind::Removed {
            index += 1;
            continue;
        }
        let block = next_change_block(rows, index);
        if !block.added.is_empty() && *budget > 0 {
            let matched = align_block(rows, block.removed.clone(), block.added.clone(), budget);
            for (r, a, pair) in matched {
                rows[block.removed.start + r].marks = pair.old;
                rows[block.added.start + a].marks = pair.new;
            }
        }
        index = block.next_index;
    }
}

/// The diff as two columns, returning the exact source indices into `rows` for
/// the left (original) and right (modified) side of each visual pair.
pub fn side_by_side_indexed(rows: &[Row]) -> Vec<(Option<usize>, Option<usize>)> {
    let mut pairs = Vec::new();
    let mut budget = MAX_DIFF_WORK;
    let mut index = 0;
    let emit_zip = |pairs: &mut Vec<(Option<usize>, Option<usize>)>,
                    rem_range: Range<usize>,
                    add_range: Range<usize>| {
        let count = rem_range.len().max(add_range.len());
        for offset in 0..count {
            let left = (offset < rem_range.len()).then_some(rem_range.start + offset);
            let right = (offset < add_range.len()).then_some(add_range.start + offset);
            pairs.push((left, right));
        }
    };
    while index < rows.len() {
        let row = &rows[index];
        match row.kind {
            RowKind::Context | RowKind::Gap => {
                pairs.push((Some(index), Some(index)));
                index += 1;
            }
            RowKind::Removed | RowKind::Added => {
                let block = next_change_block(rows, index);
                let matched =
                    align_block(rows, block.removed.clone(), block.added.clone(), &mut budget);
                let (mut r_cur, mut a_cur) = (0usize, 0usize);
                let r_base = block.removed.start;
                let a_base = block.added.start;
                for (r_match, a_match, _) in matched {
                    emit_zip(
                        &mut pairs,
                        (r_base + r_cur)..(r_base + r_match),
                        (a_base + a_cur)..(a_base + a_match),
                    );
                    pairs.push((Some(r_base + r_match), Some(a_base + a_match)));
                    r_cur = r_match + 1;
                    a_cur = a_match + 1;
                }
                emit_zip(
                    &mut pairs,
                    (r_base + r_cur)..block.removed.end,
                    (a_base + a_cur)..block.added.end,
                );
                if let Some(note_idx) = block.mid_note {
                    pairs.push((Some(note_idx), Some(note_idx)));
                }
                index = block.next_index;
            }
        }
    }
    pairs
}

/// The diff as two columns: each pair is the original's row and the
/// modified text's row. Matched replacements sit directly across from each
/// other; unmatched lines sit beside blanks or pair positionally within
/// unmatched gaps.
pub fn side_by_side(rows: &[Row]) -> Vec<(Option<Row>, Option<Row>)> {
    side_by_side_indexed(rows)
        .into_iter()
        .map(|(left, right)| (left.map(|i| rows[i].clone()), right.map(|i| rows[i].clone())))
        .collect()
}

/// How many lines the diff adds and removes.
pub fn totals(rows: &[Row]) -> (usize, usize) {
    let count = |kind: RowKind| rows.iter().filter(|row| row.kind == kind).count();
    (count(RowKind::Added), count(RowKind::Removed))
}

/// A single line expanded to 4-column visual tab stops, with its exact visual
/// column width and a single-pass raw-to-shown byte offset mapping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpandedLine {
    pub text: String,
    pub cols: usize,
    pub truncated: bool,
    /// Byte length of `text` before any trailing `…` ellipsis.
    text_limit: usize,
    /// Raw byte length consumed before stopping (at `raw.len()` or truncation).
    covered_raw_len: usize,
    /// For each raw byte `0..=covered_raw_len`, its mapped byte index in `text`.
    /// Empty when `text` is byte-for-byte identical to `raw[..covered_raw_len]`
    /// (no tabs encountered before the stop point).
    offsets: Vec<usize>,
}

impl ExpandedLine {
    /// Map sorted raw byte ranges into byte ranges of `self.text` in O(M).
    /// Ranges past a truncation boundary are clamped cleanly before `…`.
    pub fn map_raw_ranges(&self, ranges: &[Range<usize>]) -> Vec<Range<usize>> {
        if ranges.is_empty() {
            return Vec::new();
        }
        let map_pos = |pos: usize| -> usize {
            if pos >= self.covered_raw_len {
                self.text_limit
            } else if self.offsets.is_empty() {
                pos
            } else {
                self.offsets[pos]
            }
        };
        let mut mapped = Vec::with_capacity(ranges.len());
        for range in ranges {
            let start = map_pos(range.start);
            let end = map_pos(range.end);
            if start < end {
                mapped.push(start..end);
            }
        }
        mapped
    }

    /// Byte length of `text` before any truncation ellipsis.
    pub fn content_byte_len(&self) -> usize {
        self.text_limit
    }
}

/// Expand tabs in a single line to 4-column visual stops (respecting wide and
/// combining Unicode characters) and optionally cap visual columns with `…`.
pub fn expand_tabs_line(raw: &str, max_cols: Option<usize>) -> ExpandedLine {
    let has_tab = raw.as_bytes().contains(&b'\t');
    let mut text = String::with_capacity(if max_cols.is_some() {
        raw.len().min(MAX_DISPLAY_COLS * 4)
    } else {
        raw.len()
    });
    let mut offsets: Vec<usize> = if has_tab {
        Vec::with_capacity(if max_cols.is_some() {
            raw.len().min(MAX_DISPLAY_COLS * 4) + 1
        } else {
            raw.len() + 1
        })
    } else {
        Vec::new()
    };
    let mut col = 0usize;
    let mut truncated = false;
    let mut covered_raw_len = raw.len();

    for (byte_start, grapheme) in raw.grapheme_indices(true) {
        if grapheme == "\t" {
            let spaces = TAB_WIDTH - (col % TAB_WIDTH);
            if let Some(limit) = max_cols
                && col + spaces > limit
            {
                truncated = true;
                covered_raw_len = byte_start;
                break;
            }
            if has_tab {
                offsets.push(text.len());
            }
            for _ in 0..spaces {
                text.push(' ');
            }
            col += spaces;
        } else {
            let width = UnicodeWidthStr::width(grapheme);
            if let Some(limit) = max_cols
                && col + width > limit
            {
                truncated = true;
                covered_raw_len = byte_start;
                break;
            }
            if has_tab {
                let mapped = text.len();
                offsets.resize(offsets.len() + grapheme.len(), mapped);
            }
            text.push_str(grapheme);
            col += width;
        }
    }

    let text_limit = text.len();
    if has_tab {
        offsets.push(text_limit);
    }
    if truncated {
        text.push('…');
        col += 1;
    }

    ExpandedLine { text, cols: col, truncated, text_limit, covered_raw_len, offsets }
}

/// Expand tabs in multi-line text to 4-column visual stops, line by line,
/// matching [`expand_tabs_line`] byte-for-byte on every line.
pub fn expand_tabs_text(text: &str) -> String {
    if !text.as_bytes().contains(&b'\t') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let expanded = expand_tabs_line(line, None);
        out.push_str(&expanded.text);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|row| {
                let mark = match row.kind {
                    RowKind::Context => ' ',
                    RowKind::Added => '+',
                    RowKind::Removed => '-',
                    RowKind::Gap => '@',
                };
                let number = |line: Option<usize>| line.map_or("_".to_owned(), |n| n.to_string());
                format!("{mark}{}/{} {}", number(row.old_line), number(row.new_line), row.text)
            })
            .collect()
    }

    fn numbered(count: usize) -> String {
        (1..=count).map(|n| format!("line {n}\n")).collect()
    }

    #[test]
    fn changes_come_with_context_and_gaps() {
        let original = numbered(20);
        let modified = original.replace("line 10\n", "line ten\n").replace("line 19\n", "");
        let rows = unified(&original, &modified, 2);
        assert_eq!(
            shown(&rows),
            [
                "@_/_ 7 unchanged lines",
                " 8/8 line 8",
                " 9/9 line 9",
                "-10/_ line 10",
                "+_/10 line ten",
                " 11/11 line 11",
                " 12/12 line 12",
                "@_/_ 4 unchanged lines",
                " 17/17 line 17",
                " 18/18 line 18",
                "-19/_ line 19",
                " 20/19 line 20",
            ]
        );
        assert_eq!(totals(&rows), (1, 2));
    }

    #[test]
    fn new_deleted_and_unchanged_files() {
        assert_eq!(shown(&unified("", "a\nb\n", 3)), ["+_/1 a", "+_/2 b"]);
        assert_eq!(shown(&unified("a\r\nb", "", 3)), ["-1/_ a", "-2/_ b"]);
        assert!(unified("same\n", "same\n", 3).is_empty());
        assert!(unified("", "", 3).is_empty());
        // The lines after the last change are counted too.
        let rows = unified(&numbered(10), &numbered(10).replace("line 2\n", "two\n"), 1);
        assert_eq!(shown(&rows).last().unwrap(), "@_/_ 7 unchanged lines");
    }

    #[test]
    fn two_columns_pair_what_was_replaced() {
        let rows = unified("a\nb\nc\nd\n", "a\nB\nB2\nc\n", 3);
        let pairs: Vec<(String, String)> = side_by_side(&rows)
            .into_iter()
            .map(|(left, right)| {
                let text = |row: Option<Row>| row.map_or("·".to_owned(), |row| row.text);
                (text(left), text(right))
            })
            .collect();
        let expected = [("a", "a"), ("b", "B"), ("·", "B2"), ("c", "c"), ("d", "·")];
        let expected: Vec<(String, String)> =
            expected.iter().map(|(l, r)| (l.to_string(), r.to_string())).collect();
        assert_eq!(pairs, expected);
    }

    fn marked_slices(row: &Row) -> Vec<&str> {
        row.marks.iter().map(|range| &row.text[range.clone()]).collect()
    }

    #[test]
    fn word_marks_pinpoint_changed_tokens() {
        let rows = unified(
            "fn run() {\n    let x = foo(bar, 1);\n    if a && b {\n    return x;\n}\n",
            "fn run() {\n    let x = foo(baz, 1);\n    if a || b {\n    return x + 1;\n}\n",
            3,
        );
        let removed: Vec<&Row> = rows.iter().filter(|r| r.kind == RowKind::Removed).collect();
        let added: Vec<&Row> = rows.iter().filter(|r| r.kind == RowKind::Added).collect();
        assert_eq!(marked_slices(removed[0]), ["bar"]);
        assert_eq!(marked_slices(added[0]), ["baz"]);
        assert_eq!(marked_slices(removed[1]), ["&&"]);
        assert_eq!(marked_slices(added[1]), ["||"]);
        assert_eq!(marked_slices(removed[2]), Vec::<&str>::new());
        assert_eq!(marked_slices(added[2]), [" + 1"]);

        // Two-column pairing carries the marks over.
        let pairs = side_by_side(&rows);
        let first_change =
            pairs.iter().find(|(l, _)| l.as_ref().is_some_and(|r| r.kind == RowKind::Removed));
        let (left, right) = first_change.unwrap();
        assert_eq!(marked_slices(left.as_ref().unwrap()), ["bar"]);
        assert_eq!(marked_slices(right.as_ref().unwrap()), ["baz"]);
    }

    #[test]
    fn split_mode_aligns_matched_lines_in_unequal_blocks() {
        // Inserting a comment above a modified line keeps the edited line
        // paired directly across from its replacement in split mode too.
        let rows = unified("let count = 1;\n", "// bump\nlet count = 2;\n", 3);
        let pairs = side_by_side(&rows);
        assert_eq!(pairs.len(), 2);
        assert!(pairs[0].0.is_none());
        assert_eq!(pairs[0].1.as_ref().unwrap().text, "// bump");
        assert!(pairs[0].1.as_ref().unwrap().marks.is_empty());
        assert_eq!(pairs[1].0.as_ref().unwrap().text, "let count = 1;");
        assert_eq!(pairs[1].1.as_ref().unwrap().text, "let count = 2;");
        assert_eq!(marked_slices(pairs[1].0.as_ref().unwrap()), ["1"]);
        assert_eq!(marked_slices(pairs[1].1.as_ref().unwrap()), ["2"]);
    }

    #[test]
    fn word_marks_handle_unicode_graphemes_punctuation_and_budget() {
        // Combining accents stay attached to their base character as one grapheme.
        let rows = unified("a\u{0301} = 1\n", "a\u{0300} = 1\n", 3);
        let removed = rows.iter().find(|r| r.kind == RowKind::Removed).unwrap();
        let added = rows.iter().find(|r| r.kind == RowKind::Added).unwrap();
        assert_eq!(marked_slices(removed), ["a\u{0301}"]);
        assert_eq!(marked_slices(added), ["a\u{0300}"]);

        // Multibyte UTF-8 characters stay on char boundaries.
        let rows = unified("let s = \"café\";\n", "let s = \"café latte\";\n", 3);
        let added = rows.iter().find(|r| r.kind == RowKind::Added).unwrap();
        assert_eq!(marked_slices(added), [" latte"]);

        // Punctuation-only matches like shared commas do not generate confetti.
        let rows = unified("a,b,c,d,e\n", "alpha,beta,gamma,delta,epsilon\n", 3);
        assert!(rows.iter().all(|row| row.marks.is_empty()));

        // Completely unrelated lines fall back to whole-line tint.
        let rows = unified("    return Ok(value);\n", "    panic!(\"boom\");\n", 3);
        assert!(rows.iter().all(|row| row.marks.is_empty()));

        // Pathological punctuation lines are rejected cheaply by token cap & pre-filter.
        let old_block: String = (0..16).map(|i| format!("{}{i}\n", "[".repeat(3000))).collect();
        let new_block: String = (0..16).map(|i| format!("{}{i}\n", "]".repeat(3000))).collect();
        let rows = unified(&old_block, &new_block, 3);
        assert!(rows.iter().all(|row| row.marks.is_empty()));

        // Overlong lines skip inline diffing safely.
        let long_a = format!("prefix {} suffix\n", "a".repeat(MAX_WORD_DIFF_BYTES));
        let long_b = format!("prefix {} suffix\n", "b".repeat(MAX_WORD_DIFF_BYTES));
        let rows = unified(&long_a, &long_b, 3);
        assert!(rows.iter().all(|row| row.marks.is_empty()));
    }

    #[test]
    fn tab_stops_and_widths_match_visual_columns() {
        // Every variant below places 'Y' at visual column 4 (0-based).
        for (input, expected) in [
            ("\tY", "    Y"),
            ("x\tY", "x   Y"),
            ("界\tY", "界  Y"),
            ("e\u{0301}\tY", "e\u{0301}   Y"),
            ("    Y", "    Y"),
        ] {
            let expanded = expand_tabs_line(input, None);
            assert_eq!(expanded.text, expected, "for {input:?}");
            assert_eq!(expanded.cols, 5, "visual cols for {input:?}");
            let y_raw = input.find('Y').unwrap();
            let mapped = expanded.map_raw_ranges(std::slice::from_ref(&(y_raw..y_raw + 1)));
            assert_eq!(&expanded.text[mapped[0].clone()], "Y");
        }

        // 60 decomposed e + combining acute has visual width 60, less than 130 ASCII.
        let decomposed = "e\u{0301}".repeat(60);
        let ascii = "a".repeat(130);
        assert_eq!(expand_tabs_line(&decomposed, None).cols, 60);
        assert_eq!(expand_tabs_line(&ascii, None).cols, 130);

        // Truncating a long line appends an ellipsis and clamps mark endpoints cleanly.
        let long = format!("\t{}", "a".repeat(50));
        let capped = expand_tabs_line(&long, Some(10));
        assert!(capped.truncated);
        assert_eq!(capped.text, "    aaaaaa…");
        assert_eq!(capped.cols, 11);
        let mapped = capped.map_raw_ranges(&[0..1, 2..20, 30..40]);
        assert_eq!(&capped.text[mapped[0].clone()], "    ");
        assert_eq!(&capped.text[mapped[1].clone()], "aaaaa");
        assert_eq!(mapped.len(), 2, "marks entirely past truncation are dropped");
    }
}
