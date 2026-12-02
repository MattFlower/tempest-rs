//! The rows of a diff between two versions of a file, for the diff
//! viewer: changed lines with a little context around them.

use std::ops::Range;

use similar::{ChangeTag, TextDiff};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    Context,
    Added,
    Removed,
    /// Unchanged lines left out between two groups of changes.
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
    /// replaced by, a similar line on the other side. Sorted and disjoint.
    pub marks: Vec<Range<usize>>,
}

/// How many unchanged lines are shown around each change.
pub const CONTEXT: usize = 3;

/// Lines longer than this (in bytes) skip inline word diffing so minified
/// files do not slow down the diff viewer.
const MAX_WORD_DIFF_BYTES: usize = 4096;

/// Maximum `(removed * added)` pairs to match with dynamic programming; larger
/// blocks fall back to zipping by position.
const MAX_PAIR_DP: usize = 256;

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

/// Split a line into words, whitespace runs, and single punctuation characters
/// so inline diffs mark changed identifiers or symbols rather than whole
/// expressions.
fn tokenize(line: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut iter = line.char_indices().peekable();
    while let Some((start, ch)) = iter.next() {
        let mut end = start + ch.len_utf8();
        if ch.is_alphanumeric() || ch == '_' {
            while let Some(&(_, next)) = iter.peek() {
                if !(next.is_alphanumeric() || next == '_') {
                    break;
                }
                iter.next();
                end += next.len_utf8();
            }
        } else if ch.is_whitespace() {
            while let Some(&(_, next)) = iter.peek() {
                if !next.is_whitespace() {
                    break;
                }
                iter.next();
                end += next.len_utf8();
            }
        }
        tokens.push(&line[start..end]);
    }
    tokens
}

#[derive(Clone)]
struct WordDiff {
    old: Vec<Range<usize>>,
    new: Vec<Range<usize>>,
    score: usize,
}

/// Compute inline changed byte ranges for a pair of removed/added lines,
/// together with a similarity score (shared non-whitespace bytes). Returns
/// `None` if the lines have nothing meaningful in common or are too long.
fn word_diff_pair(old: &str, new: &str) -> Option<WordDiff> {
    if old.is_empty()
        || new.is_empty()
        || old == new
        || old.len() > MAX_WORD_DIFF_BYTES
        || new.len() > MAX_WORD_DIFF_BYTES
    {
        return None;
    }
    let old_tokens = tokenize(old);
    let new_tokens = tokenize(new);
    let diff = TextDiff::from_slices(&old_tokens, &new_tokens);

    let mut old_marks: Vec<Range<usize>> = Vec::new();
    let mut new_marks: Vec<Range<usize>> = Vec::new();
    let mut old_pos = 0usize;
    let mut new_pos = 0usize;
    let mut common_non_ws = 0usize;
    let mut old_non_ws = 0usize;
    let mut new_non_ws = 0usize;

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
        let is_ws = token.chars().all(char::is_whitespace);
        match change.tag() {
            ChangeTag::Equal => {
                if !is_ws {
                    common_non_ws += len;
                    old_non_ws += len;
                    new_non_ws += len;
                }
                old_pos += len;
                new_pos += len;
            }
            ChangeTag::Delete => {
                if !is_ws {
                    old_non_ws += len;
                }
                push_range(&mut old_marks, old_pos, old_pos + len);
                old_pos += len;
            }
            ChangeTag::Insert => {
                if !is_ws {
                    new_non_ws += len;
                }
                push_range(&mut new_marks, new_pos, new_pos + len);
                new_pos += len;
            }
        }
    }

    let min_non_ws = old_non_ws.min(new_non_ws);
    let max_non_ws = old_non_ws.max(new_non_ws);
    if min_non_ws == 0 {
        return (max_non_ws == 0).then_some(WordDiff { old: old_marks, new: new_marks, score: 1 });
    }
    if common_non_ws == 0 {
        return None;
    }
    // Require meaningful overlap so unrelated lines in the same hunk do not
    // get noisy marks from stray punctuation or indentation.
    if common_non_ws * 3 < min_non_ws || (common_non_ws * 5 < max_non_ws && common_non_ws < 4) {
        return None;
    }
    Some(WordDiff { old: old_marks, new: new_marks, score: common_non_ws })
}

fn mark_block_dp(
    rows: &mut [Row],
    rem_start: usize,
    rem_len: usize,
    add_start: usize,
    add_len: usize,
) {
    let mut pairs = vec![None; rem_len * add_len];
    for r in 0..rem_len {
        for a in 0..add_len {
            pairs[r * add_len + a] =
                word_diff_pair(&rows[rem_start + r].text, &rows[add_start + a].text);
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
    let (mut r, mut a) = (0, 0);
    while r < rem_len && a < add_len {
        let current = dp[r * cols + a];
        if let Some(pair) = &pairs[r * add_len + a]
            && current == pair.score + dp[(r + 1) * cols + (a + 1)]
        {
            let pair = pairs[r * add_len + a].take().unwrap();
            rows[rem_start + r].marks = pair.old;
            rows[add_start + a].marks = pair.new;
            r += 1;
            a += 1;
        } else if dp[(r + 1) * cols + a] >= dp[r * cols + (a + 1)] {
            r += 1;
        } else {
            a += 1;
        }
    }
}

/// Populate [`Row::marks`] for every contiguous run of removed and added
/// lines in `rows`.
pub fn mark_words(rows: &mut [Row]) {
    let mut index = 0;
    while index < rows.len() {
        if rows[index].kind != RowKind::Removed {
            index += 1;
            continue;
        }
        let removed = rows[index..].iter().take_while(|row| row.kind == RowKind::Removed).count();
        let added_start = index + removed;
        let added = rows[added_start..].iter().take_while(|row| row.kind == RowKind::Added).count();
        if added > 0 {
            if removed * added <= MAX_PAIR_DP {
                mark_block_dp(rows, index, removed, added_start, added);
            } else {
                for offset in 0..removed.min(added) {
                    if let Some(pair) =
                        word_diff_pair(&rows[index + offset].text, &rows[added_start + offset].text)
                    {
                        rows[index + offset].marks = pair.old;
                        rows[added_start + offset].marks = pair.new;
                    }
                }
            }
        }
        index = added_start + added;
    }
}

/// The diff as two columns: each pair is the original's row and the
/// modified text's row. Removed lines sit beside the lines that replaced
/// them; a line with no counterpart has nothing beside it.
pub fn side_by_side(rows: &[Row]) -> Vec<(Option<Row>, Option<Row>)> {
    let mut pairs = Vec::new();
    let mut index = 0;
    while index < rows.len() {
        let row = &rows[index];
        match row.kind {
            RowKind::Context | RowKind::Gap => {
                pairs.push((Some(row.clone()), Some(row.clone())));
                index += 1;
            }
            RowKind::Removed | RowKind::Added => {
                let run = |from: usize, kind: RowKind| {
                    rows[from..].iter().take_while(move |row| row.kind == kind).count()
                };
                let removed = run(index, RowKind::Removed);
                let added = run(index + removed, RowKind::Added);
                for offset in 0..removed.max(added) {
                    let left = (offset < removed).then(|| rows[index + offset].clone());
                    let right = (offset < added).then(|| rows[index + removed + offset].clone());
                    pairs.push((left, right));
                }
                index += removed + added;
            }
        }
    }
    pairs
}

/// How many lines the diff adds and removes.
pub fn totals(rows: &[Row]) -> (usize, usize) {
    let count = |kind: RowKind| rows.iter().filter(|row| row.kind == kind).count();
    (count(RowKind::Added), count(RowKind::Removed))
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
    fn word_marks_handle_unequal_blocks_unicode_and_unrelated_lines() {
        // Inserting a comment above a modified line still pairs the edited line.
        let rows = unified("let count = 1;\n", "// bump\nlet count = 2;\n", 3);
        let removed: Vec<&Row> = rows.iter().filter(|r| r.kind == RowKind::Removed).collect();
        let added: Vec<&Row> = rows.iter().filter(|r| r.kind == RowKind::Added).collect();
        assert_eq!(marked_slices(removed[0]), ["1"]);
        assert!(added[0].marks.is_empty(), "comment is purely added");
        assert_eq!(marked_slices(added[1]), ["2"]);

        // Multibyte UTF-8 characters stay on char boundaries.
        let rows = unified("let s = \"café\";\n", "let s = \"café latte\";\n", 3);
        let added = rows.iter().find(|r| r.kind == RowKind::Added).unwrap();
        assert_eq!(marked_slices(added), [" latte"]);

        // Completely unrelated lines do not get noisy punctuation marks.
        let rows = unified("    return Ok(value);\n", "    panic!(\"boom\");\n", 3);
        assert!(rows.iter().all(|row| row.marks.is_empty()));

        // Overlong lines skip inline diffing safely.
        let long_a = format!("prefix {} suffix\n", "a".repeat(MAX_WORD_DIFF_BYTES));
        let long_b = format!("prefix {} suffix\n", "b".repeat(MAX_WORD_DIFF_BYTES));
        let rows = unified(&long_a, &long_b, 3);
        assert!(rows.iter().all(|row| row.marks.is_empty()));
    }
}
