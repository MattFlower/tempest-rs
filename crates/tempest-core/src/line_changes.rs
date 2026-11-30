//! What changed in a file since a baseline (its last committed version),
//! as ranges of lines in the file as it is now. The editor marks them in
//! its gutter.

use similar::{DiffOp, TextDiff};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
}

/// One run of changed lines. Lines are numbered from 1, in the current
/// text. A deletion has no lines of its own: it sits on the line the
/// removed text came before (or the last line, at the end).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineChange {
    pub kind: ChangeKind,
    pub start_line: usize,
    pub end_line: usize,
    /// The baseline's lines that were replaced or removed.
    pub old_lines: Vec<String>,
}

fn lines(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    lines
}

pub fn compute_line_changes(baseline: &str, current: &str) -> Vec<LineChange> {
    let old = lines(baseline);
    let total = lines(current).len().max(1);
    let old_range = |start: usize, len: usize| -> Vec<String> {
        old.iter().skip(start).take(len).map(|line| line.to_string()).collect()
    };
    TextDiff::from_lines(baseline, current)
        .ops()
        .iter()
        .filter_map(|op| match *op {
            DiffOp::Equal { .. } => None,
            DiffOp::Insert { new_index, new_len, .. } => Some(LineChange {
                kind: ChangeKind::Added,
                start_line: new_index + 1,
                end_line: new_index + new_len,
                old_lines: Vec::new(),
            }),
            DiffOp::Replace { old_index, old_len, new_index, new_len } => Some(LineChange {
                kind: ChangeKind::Modified,
                start_line: new_index + 1,
                end_line: new_index + new_len,
                old_lines: old_range(old_index, old_len),
            }),
            DiffOp::Delete { old_index, old_len, new_index } => {
                let at = (new_index + 1).min(total);
                Some(LineChange {
                    kind: ChangeKind::Deleted,
                    start_line: at,
                    end_line: at,
                    old_lines: old_range(old_index, old_len),
                })
            }
        })
        .collect()
}

/// How many lines were added and removed in all.
pub fn summarize(changes: &[LineChange]) -> (usize, usize) {
    let added = changes
        .iter()
        .filter(|change| change.kind != ChangeKind::Deleted)
        .map(|change| change.end_line - change.start_line + 1)
        .sum();
    let removed = changes.iter().map(|change| change.old_lines.len()).sum();
    (added, removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(kind: ChangeKind, start_line: usize, end_line: usize, old: &[&str]) -> LineChange {
        LineChange {
            kind,
            start_line,
            end_line,
            old_lines: old.iter().map(|line| line.to_string()).collect(),
        }
    }

    #[test]
    fn no_changes() {
        assert_eq!(compute_line_changes("a\nb\n", "a\nb\n"), []);
        assert_eq!(compute_line_changes("", ""), []);
    }

    #[test]
    fn added_modified_and_deleted_ranges_in_current_line_numbers() {
        let before = "one\ntwo\nthree\nfour\nfive\n";
        let after = "one\nTWO\nthree\nextra\nfive\n";
        assert_eq!(
            compute_line_changes(before, after),
            [
                change(ChangeKind::Modified, 2, 2, &["two"]),
                change(ChangeKind::Modified, 4, 4, &["four"])
            ]
        );
        assert_eq!(
            compute_line_changes("a\nb\n", "a\nx\ny\nb\n"),
            [change(ChangeKind::Added, 2, 3, &[])]
        );
        assert_eq!(
            compute_line_changes("a\nb\nc\n", "a\nc\n"),
            [change(ChangeKind::Deleted, 2, 2, &["b"])]
        );
    }

    #[test]
    fn a_deletion_at_the_end_sits_on_the_last_line() {
        assert_eq!(
            compute_line_changes("a\nb\nc\n", "a\n"),
            [change(ChangeKind::Deleted, 1, 1, &["b", "c"])]
        );
    }

    #[test]
    fn a_new_file_is_one_added_range() {
        let changes = compute_line_changes("", "x\ny\n");
        assert_eq!(changes, [change(ChangeKind::Added, 1, 2, &[])]);
        assert_eq!(summarize(&changes), (2, 0));
        let mixed = compute_line_changes("a\nb\nc\nd\n", "a\nB\nB2\nd\ne\n");
        assert_eq!(summarize(&mixed), (3, 2));
    }
}
