//! Making a language server's change to several files at once (a rename).
//!
//! All of it is done or none of it: every new text is worked out before
//! any file is touched, a file is written only if it still holds what the
//! change was worked out from, and files already written are put back if
//! a later one cannot be. Where one cannot be put back either, that is
//! said, file by file.
//!
//! Nothing outside the worktree is changed. A server names files as it
//! likes: by a path that leads out of the workspace, or through a link in
//! it. Each is followed to where the file really is, and the change is
//! refused whole if that is anywhere else.

use std::path::{Path, PathBuf};

use serde_json::Value;
use tempest_lsp::edits::apply_text_edits;
use tempest_lsp::features::DocumentEdits;

use crate::editor_view::{read, replace_file};
use tempest_ui::lsp::uri_path;

/// The edits to one file, whatever names the server had for it.
#[derive(Clone, Debug, PartialEq)]
pub struct Located {
    /// Where the file really is, links followed.
    pub path: PathBuf,
    /// A list of the protocol's `TextEdit`.
    pub edits: Value,
    /// The versions of the document the server says its edits are of.
    pub versions: Vec<i64>,
    /// The paths the server named it by, links not followed: what it is
    /// told of a change to it by.
    pub named: Vec<String>,
}

/// A file to be changed where it lies, having no editor open on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChange {
    pub path: PathBuf,
    /// What the file held when the change was worked out.
    pub before: String,
    pub after: String,
}

/// Why a change was not made, and what of it could not be undone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failed {
    pub why: String,
    /// The files that had been changed by then and were not put back.
    pub left_changed: Vec<PathBuf>,
}

impl From<String> for Failed {
    fn from(why: String) -> Self {
        Failed { why, left_changed: Vec::new() }
    }
}

fn name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.to_string_lossy().into_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// Where a workspace really is, links followed: what the files a change
/// names are held against.
pub fn root_of(workspace: &Path) -> Result<PathBuf, String> {
    std::fs::canonicalize(workspace).map_err(|_| "the worktree's folder is not there".to_owned())
}

/// Find the file each document of a workspace edit really is, links
/// followed. `root` is from [`root_of`]. Refused if any of them is not
/// inside it. Two documents that are one file (one named through a link,
/// say) become one, with the edits of both.
pub fn locate(documents: Vec<DocumentEdits>, root: &Path) -> Result<Vec<Located>, String> {
    let mut found: Vec<Located> = Vec::new();
    for document in documents {
        let given = uri_path(&document.uri)
            .map(PathBuf::from)
            .ok_or_else(|| format!("{} is not a file", document.uri))?;
        let path =
            std::fs::canonicalize(&given).map_err(|_| format!("{} is not there", name(&given)))?;
        if !path.starts_with(root) || path == root {
            return Err(if path == given {
                format!("{} is outside the worktree", path.display())
            } else {
                format!("{} leads to {}, outside the worktree", given.display(), path.display())
            });
        }
        let Value::Array(edits) = document.edits else {
            return Err(format!("the language server's edits to {} are not a list", name(&path)));
        };
        let at = match found.iter().position(|located| located.path == path) {
            Some(at) => at,
            None => {
                found.push(Located {
                    path,
                    edits: Value::Array(Vec::new()),
                    versions: Vec::new(),
                    named: Vec::new(),
                });
                found.len() - 1
            }
        };
        let named = given.to_string_lossy().into_owned();
        if !found[at].named.contains(&named) {
            found[at].named.push(named);
        }
        // Together they are checked as the edits to one file are: two
        // that overlap are an error, not one made on top of the other.
        if let Value::Array(list) = &mut found[at].edits {
            list.extend(edits);
        }
        if let Some(version) = document.version.filter(|v| !found[at].versions.contains(v)) {
            found[at].versions.push(version);
        }
    }
    Ok(found)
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

/// Whether a path still is where its file really is, inside the
/// workspace: no part of it has been made a link since it was found.
fn in_place(path: &Path, root: &Path) -> Result<(), String> {
    match std::fs::canonicalize(path) {
        Ok(real) if real == path && real.starts_with(root) => Ok(()),
        Ok(real) => Err(format!("{} now leads to {}", name(path), real.display())),
        Err(_) => Err(format!("{} is not there any more", name(path))),
    }
}

/// Whether a file is still what its change was worked out from, where it
/// was found.
fn as_planned(change: &FileChange, root: &Path) -> Result<(), String> {
    in_place(&change.path, root)?;
    if !holds(&change.path, &change.before) {
        return Err(format!("{} was changed on disk meanwhile", name(&change.path)));
    }
    Ok(())
}

/// How a file is given new contents: [`replace_file`], but for tests.
type Put<'a> = &'a dyn Fn(&Path, &[u8]) -> std::io::Result<()>;

/// Write the changes, to files inside `root` (from [`root_of`]). If any
/// file is no longer what its change was worked out from, none is
/// written. Each is looked at again just before it is written, since
/// writing the ones before it takes time in which it can be saved by
/// someone else; if it has been, or cannot be written, those written
/// before it are put back, and any that could not be are named.
pub fn write(changes: &[FileChange], root: &Path) -> Result<(), Failed> {
    write_with(changes, root, &replace_file)
}

fn write_with(changes: &[FileChange], root: &Path, put: Put) -> Result<(), Failed> {
    for change in changes {
        as_planned(change, root)?;
    }
    for (done, change) in changes.iter().enumerate() {
        let written = as_planned(change, root).and_then(|()| {
            put(&change.path, change.after.as_bytes())
                .map_err(|error| format!("{} could not be written: {error}", name(&change.path)))
        });
        if let Err(why) = written {
            return Err(Failed { why, left_changed: restore_with(&changes[..done], root, put) });
        }
    }
    Ok(())
}

/// Put back what [`write`] wrote, and return the files that were not put
/// back: one that could not be written, or one changed again since, which
/// is left as it is, since what is there now is someone else's.
pub fn restore(changes: &[FileChange], root: &Path) -> Vec<PathBuf> {
    restore_with(changes, root, &replace_file)
}

fn restore_with(changes: &[FileChange], root: &Path, put: Put) -> Vec<PathBuf> {
    let put_back = |change: &FileChange| {
        in_place(&change.path, root).is_ok()
            && (holds(&change.path, &change.before)
                || (holds(&change.path, &change.after)
                    && put(&change.path, change.before.as_bytes()).is_ok()))
    };
    changes.iter().filter(|change| !put_back(change)).map(|change| change.path.clone()).collect()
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
    use tempest_ui::lsp::file_uri;

    fn edit(line: u64, from: u64, to: u64, text: &str) -> Value {
        json!({
            "range": {
                "start": { "line": line, "character": from },
                "end": { "line": line, "character": to },
            },
            "newText": text,
        })
    }

    /// A scratch workspace: its folder, as it really is.
    fn workspace() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("ws");
        std::fs::create_dir(&root).unwrap();
        (dir, root)
    }

    fn document(path: &Path, edits: Value, version: Option<i64>) -> DocumentEdits {
        DocumentEdits { uri: file_uri(&path.to_string_lossy()), edits, version }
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
        let (_dir, root) = workspace();
        let (a, b) = (root.join("a.txt"), root.join("b.txt"));
        std::fs::write(&a, "old one\nold two\n").unwrap();
        std::fs::write(&b, "an old 😀 old\n").unwrap();
        let files = vec![
            (a.clone(), json!([edit(0, 0, 3, "new"), edit(1, 0, 3, "new")])),
            // Columns are in UTF-16 units: the second `old` is at 10.
            (b.clone(), json!([edit(0, 3, 6, "new"), edit(0, 10, 13, "new")])),
        ];
        let changes = plan(&files).unwrap();
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "old one\nold two\n", "only planned");
        write(&changes, &root).unwrap();
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "new one\nnew two\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "an new 😀 new\n");
        // And put back; but not a file that has been changed again since,
        // which is named.
        std::fs::write(&b, "someone else's\n").unwrap();
        assert_eq!(restore(&changes, &root), std::slice::from_ref(&b));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "old one\nold two\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "someone else's\n");
        // An edit that ends inside a character (the emoji is columns 7
        // and 8) is no edit: the whole change is refused.
        let inside = vec![
            (a.clone(), json!([edit(0, 0, 3, "new")])),
            (b.clone(), json!([edit(0, 3, 8, "new")])),
        ];
        std::fs::write(&b, "an old 😀 old\n").unwrap();
        assert_eq!(
            plan(&inside).unwrap_err(),
            "the language server's edits to b.txt could not be applied"
        );
    }

    #[test]
    fn nothing_is_written_unless_all_of_it_can_be() {
        let (_dir, root) = workspace();
        let (a, b) = (root.join("a.txt"), root.join("b.txt"));
        std::fs::write(&a, "old\n").unwrap();
        std::fs::write(&b, "old\n").unwrap();
        let renamed = json!([edit(0, 0, 3, "new")]);

        // Edits that overlap, a file that is not there, one that is not text.
        let clash = json!([edit(0, 0, 3, "x"), edit(0, 2, 3, "y")]);
        let error = plan(&[(a.clone(), renamed.clone()), (b.clone(), clash)]).unwrap_err();
        assert_eq!(error, "the language server's edits to b.txt could not be applied");
        let missing = root.join("missing.txt");
        assert!(plan(&[(missing, renamed.clone())]).unwrap_err().starts_with("missing.txt cannot"));
        let binary = root.join("c.bin");
        std::fs::write(&binary, [0u8, 1, 2]).unwrap();
        assert_eq!(
            plan(&[(binary, renamed.clone())]).unwrap_err(),
            "c.bin cannot be changed: This file is not text"
        );

        // A file changed between the plan and the write: none is written.
        let changes = plan(&[(a.clone(), renamed.clone()), (b.clone(), renamed.clone())]).unwrap();
        std::fs::write(&b, "typed over\n").unwrap();
        let failed = write(&changes, &root).unwrap_err();
        assert_eq!(failed, Failed::from("b.txt was changed on disk meanwhile".to_owned()));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "old\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "typed over\n");

        // A file that cannot be written: the one written before it is put back.
        std::fs::write(&b, "old\n").unwrap();
        let locked = root.join("locked");
        std::fs::create_dir(&locked).unwrap();
        let c = locked.join("c.txt");
        std::fs::write(&c, "old\n").unwrap();
        let changes = plan(&[(a.clone(), renamed.clone()), (c.clone(), renamed)]).unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let failed = write(&changes, &root);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        let failed = failed.unwrap_err();
        assert!(failed.why.starts_with("c.txt could not be written: "), "{}", failed.why);
        assert!(failed.left_changed.is_empty());
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "old\n", "put back");
        assert_eq!(std::fs::read_to_string(&c).unwrap(), "old\n");
    }

    #[test]
    fn a_file_saved_while_the_others_are_written_is_not_written_over() {
        let (_dir, root) = workspace();
        let (a, b) = (root.join("a.txt"), root.join("b.txt"));
        std::fs::write(&a, "old\n").unwrap();
        std::fs::write(&b, "old\n").unwrap();
        let renamed = json!([edit(0, 0, 3, "new")]);
        let changes = plan(&[(a.clone(), renamed.clone()), (b.clone(), renamed)]).unwrap();
        // Both are as planned when the writing starts; the last is saved
        // by someone else while the first is being replaced.
        let put = |path: &Path, bytes: &[u8]| {
            if path == a && bytes == b"new\n" {
                std::fs::write(&b, "saved meanwhile\n").unwrap();
            }
            replace_file(path, bytes)
        };
        let failed = write_with(&changes, &root, &put).unwrap_err();
        assert_eq!(failed, Failed::from("b.txt was changed on disk meanwhile".to_owned()));
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "saved meanwhile\n", "theirs is kept");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "old\n", "and the first is put back");
    }

    #[test]
    fn files_that_cannot_be_put_back_are_named() {
        let (_dir, root) = workspace();
        let paths = ["a.txt", "b.txt", "c.txt"].map(|name| root.join(name));
        for path in &paths {
            std::fs::write(path, "old\n").unwrap();
        }
        let [a, b, c] = paths.clone();
        let renamed = json!([edit(0, 0, 3, "new")]);
        let files: Vec<(PathBuf, Value)> =
            paths.iter().map(|path| (path.clone(), renamed.clone())).collect();
        let changes = plan(&files).unwrap();
        // The third cannot be written, and then the first cannot be put back.
        let refuse = || Err(std::io::Error::other("the disk is full"));
        let put = |path: &Path, bytes: &[u8]| {
            if path == c || (path == a && bytes == b"old\n") {
                return refuse();
            }
            replace_file(path, bytes)
        };
        let failed = write_with(&changes, &root, &put).unwrap_err();
        assert_eq!(failed.why, "c.txt could not be written: the disk is full");
        assert_eq!(
            failed.left_changed,
            std::slice::from_ref(&a),
            "exactly the one that stays changed"
        );
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "new\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "old\n", "this one was put back");
        assert_eq!(std::fs::read_to_string(&c).unwrap(), "old\n");
    }

    #[test]
    fn a_file_outside_the_workspace_is_not_changed() {
        let (dir, root) = workspace();
        let outside = dir.path().canonicalize().unwrap().join("sibling");
        std::fs::create_dir(&outside).unwrap();
        let (inside, theirs) = (root.join("a.txt"), outside.join("theirs.txt"));
        std::fs::write(&inside, "old\n").unwrap();
        std::fs::write(&theirs, "old\n").unwrap();
        let renamed = json!([edit(0, 0, 3, "new")]);
        let ours = document(&inside, renamed.clone(), None);
        assert_eq!(locate(vec![ours.clone()], &root).unwrap()[0].path, inside);

        // Named outright; by a path that climbs out; through a link to
        // the file; through a link to its folder.
        let refused = |path: &Path| {
            locate(vec![ours.clone(), document(path, renamed.clone(), None)], &root).unwrap_err()
        };
        let there = theirs.display();
        assert_eq!(refused(&theirs), format!("{there} is outside the worktree"));
        let climbing = root.join("../sibling/theirs.txt");
        assert_eq!(
            refused(&climbing),
            format!("{} leads to {there}, outside the worktree", climbing.display())
        );
        let link = root.join("link.txt");
        std::os::unix::fs::symlink(&theirs, &link).unwrap();
        assert_eq!(
            refused(&link),
            format!("{} leads to {there}, outside the worktree", link.display())
        );
        let folder = root.join("vendor");
        std::os::unix::fs::symlink(&outside, &folder).unwrap();
        assert!(refused(&folder.join("theirs.txt")).ends_with("outside the worktree"));
        // A workspace whose name another's begins with is not that other.
        let alike = dir.path().canonicalize().unwrap().join("ws-2");
        std::fs::create_dir(&alike).unwrap();
        std::fs::write(alike.join("a.txt"), "old\n").unwrap();
        assert!(refused(&alike.join("a.txt")).ends_with("outside the worktree"));
        assert!(locate(vec![document(&root, renamed.clone(), None)], &root).is_err());
        assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "old\n");

        // A part of the path made a link after the file was found: the
        // write does not follow it out, and nothing is written.
        let sub = root.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("theirs.txt"), "old\n").unwrap();
        let located = locate(
            vec![ours.clone(), document(&sub.join("theirs.txt"), renamed.clone(), None)],
            &root,
        )
        .unwrap();
        let files: Vec<(PathBuf, Value)> =
            located.into_iter().map(|located| (located.path, located.edits)).collect();
        let changes = plan(&files).unwrap();
        std::fs::rename(&sub, root.join("moved")).unwrap();
        std::os::unix::fs::symlink(&outside, &sub).unwrap();
        let failed = write(&changes, &root).unwrap_err();
        assert_eq!(failed.why, format!("theirs.txt now leads to {there}"));
        assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "old\n");
        assert_eq!(std::fs::read_to_string(&inside).unwrap(), "old\n");
        // Nor does the writing itself go through a link put in the
        // file's place.
        std::fs::remove_file(&inside).unwrap();
        std::os::unix::fs::symlink(&theirs, &inside).unwrap();
        assert!(replace_file(&inside, b"new\n").is_err());
        assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "old\n");
    }

    #[test]
    fn two_names_for_one_file_are_one_file() {
        let (_dir, root) = workspace();
        let (real, link) = (root.join("a.txt"), root.join("link.txt"));
        std::fs::write(&real, "old one\nold two\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        // One edit by the file's own name, one through the link.
        let documents = vec![
            document(&real, json!([edit(0, 0, 3, "new")]), Some(4)),
            document(&link, json!([edit(1, 0, 3, "new")]), None),
        ];
        let located = locate(documents, &root).unwrap();
        assert_eq!(located.len(), 1);
        assert_eq!(located[0].path, real);
        assert_eq!(located[0].versions, [4]);
        // The server is told of it by both its names, as it gave them.
        let names = [real.to_string_lossy().into_owned(), link.to_string_lossy().into_owned()];
        assert_eq!(located[0].named, names);
        let files = vec![(located[0].path.clone(), located[0].edits.clone())];
        let changes = plan(&files).unwrap();
        write(&changes, &root).unwrap();
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "new one\nnew two\n", "both are made");
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());

        // The same place by both names: they overlap, as in one file.
        let documents = vec![
            document(&real, json!([edit(0, 0, 3, "x")]), None),
            document(&link, json!([edit(0, 1, 3, "y")]), None),
        ];
        let located = locate(documents, &root).unwrap();
        let files = vec![(located[0].path.clone(), located[0].edits.clone())];
        assert_eq!(
            plan(&files).unwrap_err(),
            "the language server's edits to a.txt could not be applied"
        );
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "new one\nnew two\n");
    }

    #[test]
    fn a_file_that_may_not_be_written_is_not_replaced() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_dir, root) = workspace();
        let (a, b) = (root.join("a.txt"), root.join("b.txt"));
        std::fs::write(&a, "old\n").unwrap();
        std::fs::write(&b, "old\n").unwrap();
        std::fs::set_permissions(&b, std::fs::Permissions::from_mode(0o444)).unwrap();
        let renamed = json!([edit(0, 0, 3, "new")]);
        let changes = plan(&[(a.clone(), renamed.clone()), (b.clone(), renamed)]).unwrap();
        let failed = write(&changes, &root).unwrap_err();
        assert!(failed.why.starts_with("b.txt could not be written: "), "{}", failed.why);
        assert!(failed.left_changed.is_empty());
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "old\n", "put back");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "old\n");
        assert_eq!(b.metadata().unwrap().permissions().mode() & 0o777, 0o444);
    }
}
