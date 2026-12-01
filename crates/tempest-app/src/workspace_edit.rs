//! Making a language server's change to several files at once (a rename).
//!
//! All of it is done or none of it: every new text is worked out before
//! any file is touched, a file is written only if it still holds what the
//! change was worked out from, and files already written are put back if
//! a later one cannot be.

use std::path::{Path, PathBuf};

use serde_json::Value;
use tempest_lsp::edits::apply_text_edits;

use crate::editor_view::{read, write_in_place};

/// A file to be changed where it lies, having no editor open on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChange {
    pub path: PathBuf,
    /// What the file held when the change was worked out.
    pub before: String,
    pub after: String,
}

fn name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.to_string_lossy().into_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// A text with a server's edits made, or why they cannot be.
pub fn edited(path: &Path, text: &str, edits: &Value) -> Result<String, String> {
    apply_text_edits(text, edits).ok_or_else(|| {
        format!("the language server's edits to {} could not be applied", name(path))
    })
}

/// Read each file and work out what it is to hold. Nothing is written.
pub fn plan(files: &[(PathBuf, Value)]) -> Result<Vec<FileChange>, String> {
    files
        .iter()
        .map(|(path, edits)| {
            let before = read(path).map_err(|error| {
                format!("{} cannot be changed: {error}", name(path))
                    .trim_end_matches('.')
                    .to_owned()
            })?;
            let after = edited(path, &before, edits)?;
            Ok(FileChange { path: path.clone(), before, after })
        })
        .collect()
}

/// Whether a file holds exactly this text.
fn holds(path: &Path, text: &str) -> bool {
    std::fs::read(path).is_ok_and(|bytes| bytes == text.as_bytes())
}

/// Write the changes. If any file is no longer what its change was worked
/// out from, none is written; if one cannot be written, those written
/// before it are put back.
pub fn write(changes: &[FileChange]) -> Result<(), String> {
    if let Some(moved) = changes.iter().find(|change| !holds(&change.path, &change.before)) {
        return Err(format!("{} was changed on disk meanwhile", name(&moved.path)));
    }
    for (done, change) in changes.iter().enumerate() {
        if let Err(error) = write_in_place(&change.path, change.after.as_bytes()) {
            restore(&changes[..done]);
            return Err(format!("{} could not be written: {error}", name(&change.path)));
        }
    }
    Ok(())
}

/// Put back what [`write`] wrote. A file changed again since is left as
/// it is: what is there now is someone else's.
pub fn restore(changes: &[FileChange]) {
    for change in changes {
        if holds(&change.path, &change.after) {
            let _ = write_in_place(&change.path, change.before.as_bytes());
        }
    }
}

/// The word at a byte of a text, or ending there: letters, digits, `_`
/// and `$`.
pub fn word_at(text: &str, offset: usize) -> Option<std::ops::Range<usize>> {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    let part = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    let start = text[..offset]
        .char_indices()
        .rev()
        .take_while(|(_, c)| part(*c))
        .last()
        .map_or(offset, |(at, _)| at);
    let end = text[offset..]
        .char_indices()
        .find(|(_, c)| !part(*c))
        .map_or(text.len(), |(at, _)| offset + at);
    (start < end).then_some(start..end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn edit(line: u64, from: u64, to: u64, text: &str) -> Value {
        json!({
            "range": {
                "start": { "line": line, "character": from },
                "end": { "line": line, "character": to },
            },
            "newText": text,
        })
    }

    #[test]
    fn the_word_at_a_place_is_found() {
        let text = "let total_1 = né$ + 2;";
        let word = |offset| word_at(text, offset).map(|range| &text[range]);
        assert_eq!(word(4), Some("total_1"));
        assert_eq!(word(7), Some("total_1"));
        assert_eq!(word(11), Some("total_1"), "the cursor just after it");
        assert_eq!(word(text.find('é').unwrap() + 1), Some("né$"), "inside a character");
        assert_eq!(word(12), None);
        assert_eq!(word(999), None);
        assert_eq!(word_at("x", 1), Some(0..1));
    }

    #[test]
    fn several_files_are_changed_together() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
        std::fs::write(&a, "old one\nold two\n").unwrap();
        std::fs::write(&b, "an old 😀 old\n").unwrap();
        let files = vec![
            (a.clone(), json!([edit(0, 0, 3, "new"), edit(1, 0, 3, "new")])),
            // Columns are in UTF-16 units: the second `old` is at 10.
            (b.clone(), json!([edit(0, 3, 6, "new"), edit(0, 10, 13, "new")])),
        ];
        let changes = plan(&files).unwrap();
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "old one\nold two\n", "only planned");
        write(&changes).unwrap();
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "new one\nnew two\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "an new 😀 new\n");
        // And put back; but not a file that has been changed again since.
        std::fs::write(&b, "someone else's\n").unwrap();
        restore(&changes);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "old one\nold two\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "someone else's\n");
    }

    #[test]
    fn nothing_is_written_unless_all_of_it_can_be() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
        std::fs::write(&a, "old\n").unwrap();
        std::fs::write(&b, "old\n").unwrap();
        let renamed = json!([edit(0, 0, 3, "new")]);

        // Edits that overlap, a file that is not there, one that is not text.
        let clash = json!([edit(0, 0, 3, "x"), edit(0, 2, 3, "y")]);
        let error = plan(&[(a.clone(), renamed.clone()), (b.clone(), clash)]).unwrap_err();
        assert_eq!(error, "the language server's edits to b.txt could not be applied");
        let missing = dir.path().join("missing.txt");
        assert!(plan(&[(missing, renamed.clone())]).unwrap_err().starts_with("missing.txt cannot"));
        let binary = dir.path().join("c.bin");
        std::fs::write(&binary, [0u8, 1, 2]).unwrap();
        assert_eq!(
            plan(&[(binary, renamed.clone())]).unwrap_err(),
            "c.bin cannot be changed: This file is not text"
        );

        // A file changed between the plan and the write: none is written.
        let changes = plan(&[(a.clone(), renamed.clone()), (b.clone(), renamed.clone())]).unwrap();
        std::fs::write(&b, "typed over\n").unwrap();
        assert_eq!(write(&changes).unwrap_err(), "b.txt was changed on disk meanwhile");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "old\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "typed over\n");

        // A file that cannot be written: the one written before it is put back.
        std::fs::write(&b, "old\n").unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        let c = locked.join("c.txt");
        std::fs::write(&c, "old\n").unwrap();
        let changes = plan(&[(a.clone(), renamed.clone()), (c.clone(), renamed)]).unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let failed = write(&changes);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(failed.unwrap_err().starts_with("c.txt could not be written: "));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "old\n", "put back");
        assert_eq!(std::fs::read_to_string(&c).unwrap(), "old\n");
    }
}
