//! What changed in a file since a baseline (either before a coding-agent
//! session or its last committed version), as ranges of lines in the file as
//! it is now. The editor marks them in its gutter, shows the old lines on
//! hover, and steps between changes.

use similar::{DiffOp, TextDiff};

/// Maximum number of baseline lines shown inside a gutter hover card.
pub const HOVER_MAX_LINES: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
}

/// Which baseline the file is compared against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BaselineSource {
    /// As the file stood before the coding-agent session touched it.
    SessionStart,
    /// The last committed version in git or jj.
    Commit,
}

/// Human-readable label for a baseline source (matches tempest2's `baselineLabel`).
pub fn baseline_label(source: BaselineSource) -> &'static str {
    match source {
        BaselineSource::Commit => "In the last commit",
        BaselineSource::SessionStart => "Before this session",
    }
}

/// Structured content for the gutter hover card of one changed range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeHover {
    pub kind: ChangeKind,
    pub verb: &'static str,
    pub heading: String,
    pub old_lines: Vec<String>,
    /// How many baseline lines were omitted past [`HOVER_MAX_LINES`].
    pub truncated: usize,
}

impl ChangeHover {
    pub fn for_change(change: &LineChange, source: BaselineSource) -> Self {
        match change.kind {
            ChangeKind::Added => {
                let origin = match source {
                    BaselineSource::Commit => "last committed",
                    BaselineSource::SessionStart => "from before this session",
                };
                Self {
                    kind: ChangeKind::Added,
                    verb: "Added",
                    heading: format!("not in the version {origin}"),
                    old_lines: Vec::new(),
                    truncated: 0,
                }
            }
            kind => {
                let shown: Vec<String> =
                    change.old_lines.iter().take(HOVER_MAX_LINES).cloned().collect();
                let truncated = change.old_lines.len().saturating_sub(shown.len());
                let verb = if kind == ChangeKind::Deleted { "Deleted" } else { "Changed" };
                Self {
                    kind,
                    verb,
                    heading: format!("{}:", baseline_label(source).to_lowercase()),
                    old_lines: shown,
                    truncated,
                }
            }
        }
    }
}

/// Markdown hover text matching tempest2's `hoverMarkdown` in
/// `session-change-markers.ts` (including a code fence longer than any
/// backtick run inside the baseline lines).
pub fn hover_markdown(change: &LineChange, language: &str, source: BaselineSource) -> String {
    let hover = ChangeHover::for_change(change, source);
    if hover.kind == ChangeKind::Added {
        return format!("**{}** · {}", hover.verb, hover.heading);
    }
    let body = hover.old_lines.join("\n");
    let longest = longest_backtick_run(&body).max(2);
    let fence = "`".repeat(longest + 1);
    let more = if hover.truncated > 0 {
        format!("\n\n… {} more lines", hover.truncated)
    } else {
        String::new()
    };
    format!("**{}** · {}\n\n{fence}{language}\n{body}\n{fence}{more}", hover.verb, hover.heading)
}

fn longest_backtick_run(text: &str) -> usize {
    let (mut best, mut run) = (0usize, 0usize);
    for byte in text.bytes() {
        if byte == b'`' {
            run += 1;
            best = best.max(run);
        } else {
            run = 0;
        }
    }
    best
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

/// The change covering 1-based `line`, if any.
pub fn change_at_line(changes: &[LineChange], line: usize) -> Option<&LineChange> {
    if line == 0 {
        return None;
    }
    changes.iter().find(|change| line >= change.start_line && line <= change.end_line)
}

/// The next (`forward == true`) or previous (`forward == false`) change from
/// 1-based `current_line`, wrapping around at the ends of the file.
pub fn adjacent_change(
    changes: &[LineChange],
    current_line: usize,
    forward: bool,
) -> Option<&LineChange> {
    if changes.is_empty() {
        return None;
    }
    if forward {
        changes.iter().find(|change| change.start_line > current_line).or_else(|| changes.first())
    } else {
        changes
            .iter()
            .rev()
            .find(|change| change.end_line < current_line)
            .or_else(|| changes.last())
    }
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

    #[test]
    fn baseline_labels_and_hover_content_match_tempest2() {
        assert_eq!(baseline_label(BaselineSource::SessionStart), "Before this session");
        assert_eq!(baseline_label(BaselineSource::Commit), "In the last commit");

        let added = change(ChangeKind::Added, 2, 3, &[]);
        assert_eq!(
            hover_markdown(&added, "rust", BaselineSource::SessionStart),
            "**Added** · not in the version from before this session"
        );
        assert_eq!(
            hover_markdown(&added, "rust", BaselineSource::Commit),
            "**Added** · not in the version last committed"
        );

        let modified = change(ChangeKind::Modified, 4, 4, &["let x = 1;"]);
        assert_eq!(
            hover_markdown(&modified, "rust", BaselineSource::SessionStart),
            "**Changed** · before this session:\n\n```rust\nlet x = 1;\n```"
        );

        let deleted = change(ChangeKind::Deleted, 2, 2, &["```fence```"]);
        assert_eq!(
            hover_markdown(&deleted, "markdown", BaselineSource::Commit),
            "**Deleted** · in the last commit:\n\n````markdown\n```fence```\n````"
        );

        // Long replacements are truncated at HOVER_MAX_LINES with the remainder noted.
        let many: Vec<String> = (1..=45).map(|i| format!("line {i}")).collect();
        let big =
            LineChange { kind: ChangeKind::Modified, start_line: 1, end_line: 1, old_lines: many };
        let hover = ChangeHover::for_change(&big, BaselineSource::SessionStart);
        assert_eq!(hover.old_lines.len(), HOVER_MAX_LINES);
        assert_eq!(hover.truncated, 5);
        assert!(
            hover_markdown(&big, "text", BaselineSource::SessionStart).ends_with("… 5 more lines")
        );
    }

    #[test]
    fn change_lookup_and_adjacent_navigation_wrap_around() {
        let changes = vec![
            change(ChangeKind::Added, 3, 5, &[]),
            change(ChangeKind::Modified, 10, 12, &["old"]),
            change(ChangeKind::Deleted, 20, 20, &["gone"]),
        ];

        assert_eq!(change_at_line(&changes, 0), None);
        assert_eq!(change_at_line(&changes, 2), None);
        assert_eq!(change_at_line(&changes, 3), Some(&changes[0]));
        assert_eq!(change_at_line(&changes, 5), Some(&changes[0]));
        assert_eq!(change_at_line(&changes, 20), Some(&changes[2]));

        // Forward from before first, from inside a change, and wrapping past the last.
        assert_eq!(adjacent_change(&changes, 1, true), Some(&changes[0]));
        assert_eq!(adjacent_change(&changes, 3, true), Some(&changes[1]));
        assert_eq!(adjacent_change(&changes, 4, true), Some(&changes[1]));
        assert_eq!(adjacent_change(&changes, 12, true), Some(&changes[2]));
        assert_eq!(adjacent_change(&changes, 20, true), Some(&changes[0]));
        assert_eq!(adjacent_change(&changes, 25, true), Some(&changes[0]));

        // Backward from after last, from inside a change, and wrapping before the first.
        assert_eq!(adjacent_change(&changes, 25, false), Some(&changes[2]));
        assert_eq!(adjacent_change(&changes, 20, false), Some(&changes[1]));
        assert_eq!(adjacent_change(&changes, 11, false), Some(&changes[0]));
        assert_eq!(adjacent_change(&changes, 5, false), Some(&changes[2]));
        assert_eq!(adjacent_change(&changes, 3, false), Some(&changes[2]));
        assert_eq!(adjacent_change(&changes, 1, false), Some(&changes[2]));

        assert_eq!(adjacent_change(&[], 1, true), None);
        assert_eq!(adjacent_change(&[], 1, false), None);
    }
}
