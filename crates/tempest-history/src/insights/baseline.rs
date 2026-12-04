//! Working out what a file was before a session changed it, by undoing
//! the session's edits from the file as it is now.

use super::FileEditOp;

/// The file before these edits, newest undone first. `Some("")` when
/// the session created it; `None` when it cannot be worked out.
pub fn undo_edits(current: &str, ops: &[FileEditOp]) -> Option<String> {
    let mut text = current.to_owned();
    for op in ops.iter().rev() {
        match op {
            FileEditOp::Create => return Some(String::new()),
            FileEditOp::Write { created } => return (*created == Some(true)).then(String::new),
            FileEditOp::Opaque => return None,
            FileEditOp::Replace(edits) => {
                for edit in edits.iter().rev() {
                    text = undo_replace(&text, &edit.old_text, &edit.new_text, edit.all)?;
                }
            }
        }
    }
    Some(text)
}

/// Bounded variant of [`undo_edits`] that checks the exact resulting byte
/// length before allocating on every replacement step so repeated replace-all
/// expansions cannot exhaust memory before the caller's size check.
pub fn undo_edits_bounded(
    current: &str,
    ops: &[FileEditOp],
    max_bytes: usize,
) -> Result<Option<String>, String> {
    if current.len() > max_bytes {
        return Err(format!(
            "Session baseline is too large to diff (exceeds {} MB).",
            max_bytes / (1024 * 1024)
        ));
    }
    let mut text = current.to_owned();
    for op in ops.iter().rev() {
        match op {
            FileEditOp::Create => return Ok(Some(String::new())),
            FileEditOp::Write { created } => {
                return Ok((*created == Some(true)).then(String::new));
            }
            FileEditOp::Opaque => return Ok(None),
            FileEditOp::Replace(edits) => {
                for edit in edits.iter().rev() {
                    match undo_replace_bounded(
                        &text,
                        &edit.old_text,
                        &edit.new_text,
                        edit.all,
                        max_bytes,
                    )? {
                        Some(next) => text = next,
                        None => return Ok(None),
                    }
                }
            }
        }
    }
    Ok(Some(text))
}

fn undo_replace_bounded(
    text: &str,
    old_text: &str,
    new_text: &str,
    all: bool,
    max_bytes: usize,
) -> Result<Option<String>, String> {
    if old_text == new_text {
        return Ok(Some(text.to_owned()));
    }
    if new_text.is_empty() {
        return Ok(None);
    }
    let Some(first) = text.find(new_text) else {
        return Ok(None);
    };
    let too_large = || {
        format!(
            "Session baseline is too large to diff (exceeds {} MB).",
            (max_bytes / (1024 * 1024)).max(1)
        )
    };
    if all {
        let count = text.matches(new_text).count();
        let next_len = if old_text.len() >= new_text.len() {
            let growth = old_text.len() - new_text.len();
            let added = count.checked_mul(growth).ok_or_else(too_large)?;
            text.len().checked_add(added).ok_or_else(too_large)?
        } else {
            let shrink = new_text.len() - old_text.len();
            text.len().saturating_sub(count.saturating_mul(shrink))
        };
        if next_len > max_bytes {
            return Err(too_large());
        }
        return Ok(Some(text.replace(new_text, old_text)));
    }
    let next = first + text[first..].chars().next().map_or(1, char::len_utf8);
    if text[next..].contains(new_text) {
        return Ok(None);
    }
    let next_len = text.len() - new_text.len() + old_text.len();
    if next_len > max_bytes {
        return Err(too_large());
    }
    Ok(Some(format!("{}{old_text}{}", &text[..first], &text[first + new_text.len()..])))
}

fn undo_replace(text: &str, old_text: &str, new_text: &str, all: bool) -> Option<String> {
    if old_text == new_text {
        return Some(text.to_owned());
    }
    // A pure deletion leaves nothing to find.
    if new_text.is_empty() {
        return None;
    }
    let first = text.find(new_text)?;
    if all {
        return Some(text.replace(new_text, old_text));
    }
    // Found twice: there is no telling which one the edit made.
    let next = first + text[first..].chars().next().map_or(1, char::len_utf8);
    if text[next..].contains(new_text) {
        return None;
    }
    Some(format!("{}{old_text}{}", &text[..first], &text[first + new_text.len()..]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::insights::ReplaceEdit;

    fn replace(old: &str, new: &str, all: bool) -> FileEditOp {
        FileEditOp::Replace(vec![ReplaceEdit { old_text: old.into(), new_text: new.into(), all }])
    }

    #[test]
    fn replacements_are_undone_newest_first() {
        let ops = [replace("one", "two", false), replace("two", "three", false)];
        assert_eq!(undo_edits("a three b", &ops).as_deref(), Some("a one b"));
        // Several edits in one call, and one that replaced every occurrence.
        let multi = FileEditOp::Replace(vec![
            ReplaceEdit { old_text: "x".into(), new_text: "y".into(), all: true },
            ReplaceEdit { old_text: "end".into(), new_text: "END".into(), all: false },
        ]);
        assert_eq!(undo_edits("y y END", &[multi]).as_deref(), Some("x x end"));
        assert_eq!(undo_edits("same", &[replace("k", "k", false)]).as_deref(), Some("same"));
        assert_eq!(undo_edits("untouched", &[]).as_deref(), Some("untouched"));
    }

    #[test]
    fn a_created_file_was_empty_and_an_overwrite_is_unknown() {
        assert_eq!(
            undo_edits("now", &[FileEditOp::Create, replace("a", "now", false)]).as_deref(),
            Some("")
        );
        assert_eq!(
            undo_edits("now", &[FileEditOp::Write { created: Some(true) }]).as_deref(),
            Some("")
        );
        assert_eq!(undo_edits("now", &[FileEditOp::Write { created: Some(false) }]), None);
        assert_eq!(undo_edits("now", &[FileEditOp::Write { created: None }]), None);
        assert_eq!(undo_edits("now", &[FileEditOp::Opaque]), None);
    }

    #[test]
    fn missing_or_ambiguous_text_cannot_be_undone() {
        assert_eq!(undo_edits("nothing here", &[replace("a", "b!", false)]), None);
        assert_eq!(undo_edits("dup dup", &[replace("x", "dup", false)]), None);
        assert_eq!(undo_edits("text", &[replace("deleted", "", false)]), None);
        // Overlapping matches count as two.
        assert_eq!(undo_edits("aaa", &[replace("b", "aa", false)]), None);
    }

    #[test]
    fn bounded_undo_edits_rejects_expanding_replacements_before_allocating() {
        // 30 doubling reverse-edits would expand 1 byte to 1 GiB if allocated!
        let mut ops = Vec::new();
        for _ in 0..30 {
            ops.push(replace("xx", "x", true));
        }
        let err = undo_edits_bounded("x", &ops, 1024).unwrap_err();
        assert!(err.contains("too large"), "{err}");

        // Within the cap succeeds normally.
        let small = [replace("xx", "x", true), replace("xx", "x", true)];
        assert_eq!(undo_edits_bounded("x", &small, 16).unwrap().as_deref(), Some("xxxx"));
    }
}
