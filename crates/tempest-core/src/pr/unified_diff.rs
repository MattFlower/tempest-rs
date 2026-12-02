//! Reading a diff as `git diff` (and `gh pr diff`) writes one, into the
//! files it changes and the rows the diff viewer shows for each.

use crate::diff::{Row, RowKind};
use crate::vcs::git_changes::ChangeType;

/// One file in a diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffFile {
    pub path: String,
    /// Where a renamed or copied file came from.
    pub old_path: Option<String>,
    pub status: ChangeType,
    pub binary: bool,
    pub additions: usize,
    pub deletions: usize,
    /// Hunk headers are [`RowKind::Gap`] rows.
    pub rows: Vec<Row>,
}

/// A path as git quotes one that has unusual characters in it:
/// `"dir/caf\303\251.txt"`. Anything unquoted is returned as it is.
pub fn unquote_git_path(path: &str) -> String {
    let Some(body) = path.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')) else {
        return path.to_owned();
    };
    let source = body.as_bytes();
    let mut bytes = Vec::with_capacity(source.len());
    let mut index = 0;
    while index < source.len() {
        if source[index] != b'\\' {
            bytes.push(source[index]);
            index += 1;
            continue;
        }
        // Up to three octal digits: one byte of the name.
        let digits =
            source[index + 1..].iter().take(3).take_while(|b| (b'0'..=b'7').contains(b)).count();
        if digits > 0 {
            let value = source[index + 1..index + 1 + digits]
                .iter()
                .fold(0u32, |n, b| n * 8 + u32::from(b - b'0'));
            bytes.push((value & 0xff) as u8);
            index += 1 + digits;
            continue;
        }
        let escaped = match source.get(index + 1) {
            Some(b'a') => Some(7),
            Some(b'b') => Some(8),
            Some(b't') => Some(9),
            Some(b'n') => Some(10),
            Some(b'v') => Some(11),
            Some(b'f') => Some(12),
            Some(b'r') => Some(13),
            Some(b'"') => Some(b'"'),
            Some(b'\\') => Some(b'\\'),
            _ => None,
        };
        match escaped {
            Some(byte) => {
                bytes.push(byte);
                index += 2;
            }
            None => {
                bytes.push(b'\\');
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// A path without its quoting and its `a/` or `b/`.
fn clean_path(path: &str) -> String {
    let path = unquote_git_path(path);
    path.strip_prefix("a/").or_else(|| path.strip_prefix("b/")).unwrap_or(&path).to_owned()
}

/// Where a quoted token that starts at `start` ends.
fn quoted_token_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut index = start + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 1,
            b'"' => return Some(index + 1),
            _ => {}
        }
        index += 1;
    }
    None
}

/// The two paths of a `diff --git a/x b/y` line. Paths may hold spaces,
/// so the line cannot simply be split.
pub fn parse_diff_git_header(line: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix("diff --git ")?;
    if rest.starts_with('"') {
        let end = quoted_token_end(rest, 0)?;
        let second = rest.get(end..)?.strip_prefix(' ')?;
        return Some((clean_path(&rest[..end]), clean_path(second)));
    }
    if !rest.starts_with("a/") {
        return None;
    }
    if let Some(quote) = rest.find('"') {
        let first = rest[..quote].strip_suffix(' ')?;
        return Some((clean_path(first), clean_path(&rest[quote..])));
    }
    // The usual case: the same path twice.
    if rest.len() % 2 == 1 && rest.is_char_boundary(rest.len() / 2) {
        let (first, second) = rest.split_at(rest.len() / 2);
        if let Some(second) = second.strip_prefix(" b/")
            && first[2..] == *second
        {
            return Some((second.to_owned(), second.to_owned()));
        }
    }
    let at = rest.rfind(" b/")?;
    Some((rest[2..at].to_owned(), rest[at + 3..].to_owned()))
}

/// The path of a `--- a/x` or `+++ b/x` line; `None` for `/dev/null`.
fn marker_path(line: &str) -> Option<String> {
    let path = line.get(4..)?;
    let path = path.strip_suffix('\t').unwrap_or(path);
    (path != "/dev/null").then(|| clean_path(path))
}

/// The line numbers a hunk starts at: `@@ -12,3 +14,5 @@`.
fn hunk_start(line: &str) -> Option<(usize, usize)> {
    let rest = line.strip_prefix("@@ -")?;
    let (ranges, _) = rest.split_once(" @@")?;
    let (old, new) = ranges.split_once(" +")?;
    let first = |range: &str| range.split(',').next()?.parse::<usize>().ok();
    Some((first(old)?, first(new)?))
}

/// Split a diff into its files and populate word-level marks within a shared
/// work budget.
pub fn parse_unified_diff(diff: &str) -> Vec<DiffFile> {
    let mut files = parse_unified_diff_raw(diff);
    let mut budget = 200_000;
    for file in &mut files {
        crate::diff::mark_words_with_budget(&mut file.rows, &mut budget);
    }
    files
}

/// Split a diff into its files without computing word-level marks yet, so
/// callers that display one file at a time can mark it on demand.
pub fn parse_unified_diff_raw(diff: &str) -> Vec<DiffFile> {
    let mut files: Vec<DiffFile> = Vec::new();
    let (mut old_no, mut new_no, mut in_hunk) = (0, 0, false);
    let mut lines: Vec<&str> = diff.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let row = |kind, old_line, new_line, text: &str| Row {
        kind,
        old_line,
        new_line,
        text: text.to_owned(),
        marks: Vec::new(),
    };
    for line in lines {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.starts_with("diff --git ") {
            let header = parse_diff_git_header(line);
            files.push(DiffFile {
                path: header.as_ref().map_or_else(|| line[11..].to_owned(), |(_, new)| new.clone()),
                old_path: header.map(|(old, _)| old),
                status: ChangeType::Modified,
                binary: false,
                additions: 0,
                deletions: 0,
                rows: Vec::new(),
            });
            in_hunk = false;
            continue;
        }
        let Some(file) = files.last_mut() else {
            continue;
        };
        if !in_hunk || line.starts_with("@@") {
            if line.starts_with("new file mode") {
                file.status = ChangeType::Added;
            } else if line.starts_with("deleted file mode") {
                file.status = ChangeType::Deleted;
            } else if let Some(from) = line.strip_prefix("rename from ") {
                file.status = ChangeType::Renamed;
                file.old_path = Some(unquote_git_path(from));
            } else if let Some(to) = line.strip_prefix("rename to ") {
                file.path = unquote_git_path(to);
            } else if let Some(from) = line.strip_prefix("copy from ") {
                file.status = ChangeType::Copied;
                file.old_path = Some(unquote_git_path(from));
            } else if let Some(to) = line.strip_prefix("copy to ") {
                file.path = unquote_git_path(to);
            } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
                file.binary = true;
            } else if line.starts_with("--- ") {
                if let Some(path) = marker_path(line) {
                    file.old_path = Some(path);
                }
            } else if line.starts_with("+++ ")
                && let Some(path) = marker_path(line)
            {
                file.path = path;
            }
            if let Some((old, new)) = hunk_start(line) {
                (old_no, new_no, in_hunk) = (old, new, true);
                file.rows.push(row(RowKind::Gap, None, None, line));
            }
            continue;
        }
        match line.chars().next() {
            Some('+') => {
                file.rows.push(row(RowKind::Added, None, Some(new_no), &line[1..]));
                new_no = new_no.saturating_add(1);
                file.additions += 1;
            }
            Some('-') => {
                file.rows.push(row(RowKind::Removed, Some(old_no), None, &line[1..]));
                old_no = old_no.saturating_add(1);
                file.deletions += 1;
            }
            // "\ No newline at end of file"
            Some('\\') => file.rows.push(row(RowKind::Gap, None, None, line)),
            _ => {
                let text = line.get(1..).unwrap_or_default();
                file.rows.push(row(RowKind::Context, Some(old_no), Some(new_no), text));
                old_no = old_no.saturating_add(1);
                new_no = new_no.saturating_add(1);
            }
        }
    }
    for file in &mut files {
        if file.status == ChangeType::Deleted
            && let Some(old) = file.old_path.clone()
        {
            file.path = old;
        }
        let moved = matches!(file.status, ChangeType::Renamed | ChangeType::Copied);
        if !moved && file.old_path.as_deref() == Some(file.path.as_str()) {
            file.old_path = None;
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_paths_are_unquoted() {
        assert_eq!(unquote_git_path("plain/path.rs"), "plain/path.rs");
        assert_eq!(unquote_git_path("\"dir/caf\\303\\251.txt\""), "dir/café.txt");
        assert_eq!(
            unquote_git_path("\"tab\\there \\\"q\\\" back\\\\slash\""),
            "tab\there \"q\" back\\slash"
        );
        assert_eq!(unquote_git_path("\"odd\\q\""), "odd\\q");
        assert_eq!(unquote_git_path("\""), "\"");
    }

    #[test]
    fn the_diff_header_names_both_paths() {
        let header = |line: &str| parse_diff_git_header(line);
        let pair = |old: &str, new: &str| Some((old.to_owned(), new.to_owned()));
        assert_eq!(header("diff --git a/src/a.rs b/src/a.rs"), pair("src/a.rs", "src/a.rs"));
        assert_eq!(
            header("diff --git a/my file.txt b/my file.txt"),
            pair("my file.txt", "my file.txt")
        );
        assert_eq!(header("diff --git a/old.rs b/new.rs"), pair("old.rs", "new.rs"));
        assert_eq!(
            header("diff --git \"a/caf\\303\\251.txt\" \"b/caf\\303\\251.txt\""),
            pair("café.txt", "café.txt")
        );
        assert_eq!(
            header("diff --git a/plain.txt \"b/caf\\303\\251.txt\""),
            pair("plain.txt", "café.txt")
        );
        assert_eq!(header("diff --git something else"), None);
        assert_eq!(header("not a header"), None);
    }

    const DIFF: &str = "diff --git a/src/a.rs b/src/a.rs
index 1111111..2222222 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -1,4 +1,5 @@ fn main() {
 one
-two
+TWO
+two and a half
 three
\\ No newline at end of file
@@ -10 +11,2 @@
 ten
+eleven
diff --git a/new file.txt b/new file.txt
new file mode 100644
index 0000000..3333333
--- /dev/null
+++ b/new file.txt
@@ -0,0 +1,2 @@
+hello
+--- not a marker
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
diff --git a/old/name.rs b/new/name.rs
similarity index 90%
rename from old/name.rs
rename to new/name.rs
diff --git a/image.png b/image.png
Binary files a/image.png and b/image.png differ
";

    #[test]
    fn a_diff_is_split_into_files_and_rows() {
        let files = parse_unified_diff(DIFF);
        let shown: Vec<(&str, ChangeType, usize, usize)> =
            files.iter().map(|f| (f.path.as_str(), f.status, f.additions, f.deletions)).collect();
        assert_eq!(
            shown,
            [
                ("src/a.rs", ChangeType::Modified, 3, 1),
                ("new file.txt", ChangeType::Added, 2, 0),
                ("gone.txt", ChangeType::Deleted, 0, 1),
                ("new/name.rs", ChangeType::Renamed, 0, 0),
                ("image.png", ChangeType::Modified, 0, 0),
            ]
        );
        assert_eq!(files[0].old_path, None, "the same path is not an old path");
        assert_eq!(files[3].old_path.as_deref(), Some("old/name.rs"));
        assert!(files[4].binary && files[4].rows.is_empty());

        let rows: Vec<String> = files[0]
            .rows
            .iter()
            .map(|row| {
                let number = |line: Option<usize>| line.map_or("_".to_owned(), |n| n.to_string());
                format!(
                    "{:?} {}/{} {}",
                    row.kind,
                    number(row.old_line),
                    number(row.new_line),
                    row.text
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                "Gap _/_ @@ -1,4 +1,5 @@ fn main() {",
                "Context 1/1 one",
                "Removed 2/_ two",
                "Added _/2 TWO",
                "Added _/3 two and a half",
                "Context 3/4 three",
                "Gap _/_ \\ No newline at end of file",
                "Gap _/_ @@ -10 +11,2 @@",
                "Context 10/11 ten",
                "Added _/12 eleven",
            ]
        );
        // Inside a hunk, a line that looks like a marker is content.
        assert_eq!(files[1].rows.last().unwrap().text, "--- not a marker");
        assert!(parse_unified_diff("").is_empty());
        assert!(parse_unified_diff("no diff here\n").is_empty());
    }

    #[test]
    fn parsed_patch_rows_carry_word_marks() {
        let diff = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,3 @@
 fn demo() {
-    let value = old_call(42);
+    let value = new_call(42);
 }
";
        let files = parse_unified_diff(diff);
        let removed = files[0].rows.iter().find(|r| r.kind == RowKind::Removed).unwrap();
        let added = files[0].rows.iter().find(|r| r.kind == RowKind::Added).unwrap();
        fn slices(r: &Row) -> Vec<&str> {
            r.marks.iter().map(|m| &r.text[m.clone()]).collect()
        }
        assert_eq!(slices(removed), ["old_call"]);
        assert_eq!(slices(added), ["new_call"]);

        // An unterminated last line has `\ No newline at end of file` between
        // the removal and insertion; it must not break replacement pairing.
        let no_eof = "\
diff --git a/src/end.rs b/src/end.rs
--- a/src/end.rs
+++ b/src/end.rs
@@ -1 +1 @@
-let result = old_val;
\\ No newline at end of file
+let result = new_val;
";
        let files = parse_unified_diff(no_eof);
        let removed = files[0].rows.iter().find(|r| r.kind == RowKind::Removed).unwrap();
        let added = files[0].rows.iter().find(|r| r.kind == RowKind::Added).unwrap();
        assert_eq!(slices(removed), ["old_val"]);
        assert_eq!(slices(added), ["new_val"]);
    }
}
