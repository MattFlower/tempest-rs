//! The rows of a diff between two versions of a file, for the diff
//! viewer: changed lines with a little context around them.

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
}

/// How many unchanged lines are shown around each change.
pub const CONTEXT: usize = 3;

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
                });
            }
            reached = op.old_range().end;
        }
    }
    let total = original.lines().count();
    if !rows.is_empty() && total > reached {
        rows.push(gap(total - reached));
    }
    rows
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
}
