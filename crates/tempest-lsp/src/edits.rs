//! Applying the text edits a language server answers with (formatting,
//! code actions) to a document's text.
//!
//! The protocol counts columns in UTF-16 code units; Rust strings are
//! UTF-8. The conversion happens here and nowhere else.

use serde_json::Value;

/// The byte offset of an LSP position. Past the end of a line it is the
/// line's end; past the last line, the text's. A column inside a
/// character (between the two UTF-16 units of one) is the character's end:
/// good enough to go somewhere, not to change text. For that there is
/// [`edit_offset`].
pub fn position_offset(text: &str, line: u64, character: u64) -> usize {
    locate(text, line, character).0
}

/// The byte offset an edit starts or ends at: as [`position_offset`], but
/// a column inside a character names no place in the text, and is `None`.
/// Rounded to the character's end it would be a valid edit to other text
/// than the server meant.
pub fn edit_offset(text: &str, line: u64, character: u64) -> Option<usize> {
    let (offset, exact) = locate(text, line, character);
    exact.then_some(offset)
}

/// The byte offset of a position, and whether the position is that byte
/// exactly (or past a line's or the text's end) and not inside a character.
fn locate(text: &str, line: u64, character: u64) -> (usize, bool) {
    let mut start = 0;
    for _ in 0..line {
        match text[start..].find('\n') {
            Some(newline) => start += newline + 1,
            None => return (text.len(), true),
        }
    }
    let end = text[start..].find('\n').map_or(text.len(), |newline| start + newline);
    // A line that ends in CR LF does not include the CR.
    let end = if text[start..end].ends_with('\r') { end - 1 } else { end };
    let mut units = 0;
    for (offset, c) in text[start..end].char_indices() {
        if units >= character {
            return (start + offset, units == character);
        }
        units += c.len_utf16() as u64;
    }
    (end, units <= character)
}

/// The position of a byte offset, with the column in UTF-16 code units.
pub fn offset_position(text: &str, offset: usize) -> (u64, u64) {
    let before = &text[..offset.min(text.len())];
    let line = before.matches('\n').count() as u64;
    let start = before.rfind('\n').map_or(0, |newline| newline + 1);
    let character = before[start..].chars().map(|c| c.len_utf16() as u64).sum();
    (line, character)
}

/// Whether a server's capabilities say it formats documents (or, with
/// `range`, parts of them). The capability is `true` or an options object.
pub fn advertises_formatting(capabilities: &Value, range: bool) -> bool {
    let name = if range { "documentRangeFormattingProvider" } else { "documentFormattingProvider" };
    match &capabilities[name] {
        Value::Bool(flag) => *flag,
        Value::Object(_) => true,
        _ => false,
    }
}

/// Apply `TextEdit[]` to `text`. `None` if the answer is not a list of
/// edits, two of them overlap, or one starts or ends inside a character,
/// in which case nothing should be changed.
pub fn apply_text_edits(text: &str, edits: &Value) -> Option<String> {
    apply_text_edits_with_cursor(text, edits, 0).map(|(out, _)| out)
}

/// As [`apply_text_edits`], and also maps a byte offset (`cursor`) in `text`
/// to its corresponding byte offset in the edited text.
pub fn apply_text_edits_with_cursor(
    text: &str,
    edits: &Value,
    cursor: usize,
) -> Option<(String, usize)> {
    let mut ranges: Vec<(usize, usize, &str)> = Vec::new();
    for edit in edits.as_array()? {
        let position = |end: &str| {
            let at = &edit["range"][end];
            edit_offset(text, at["line"].as_u64()?, at["character"].as_u64()?)
        };
        let (start, end) = (position("start")?, position("end")?);
        if start > end {
            return None;
        }
        ranges.push((start, end, edit["newText"].as_str()?));
    }
    // From the end backwards, so earlier offsets stay true. Edits at one
    // point keep the order the server gave them.
    let mut order: Vec<usize> = (0..ranges.len()).collect();
    order.sort_by_key(|&index| (ranges[index].0, index));
    let mut out = text.to_owned();
    let mut cursor = cursor.min(text.len());
    let mut limit = text.len();
    for &index in order.iter().rev() {
        let (start, end, new_text) = ranges[index];
        if end > limit {
            return None;
        }
        // Shrink the edit's unchanged prefix and suffix when tracking the
        // cursor so a whole-line or whole-document replacement keeps the
        // cursor next to the same characters.
        let (t_start, t_end, t_new) = trim_common(&out[start..end], new_text, start);
        out.replace_range(start..end, new_text);
        if cursor >= t_end {
            cursor = cursor - (t_end - t_start) + t_new.len();
        } else if cursor > t_start {
            cursor = t_start + t_new.len();
        }
        limit = start;
    }
    Some((out, cursor))
}

/// Strip matching UTF-8 prefix and suffix from `(old, new)` to find the
/// minimal changed span starting at `base`.
fn trim_common<'a>(old: &str, new: &'a str, base: usize) -> (usize, usize, &'a str) {
    let prefix = old
        .char_indices()
        .zip(new.char_indices())
        .take_while(|((_, a), (_, b))| a == b)
        .last()
        .map_or(0, |((i, a), _)| i + a.len_utf8());
    let old_rest = &old[prefix..];
    let new_rest = &new[prefix..];
    let suffix = old_rest
        .chars()
        .rev()
        .zip(new_rest.chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum::<usize>();
    (base + prefix, base + old.len() - suffix, &new[prefix..new.len() - suffix])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn edit(start: (u64, u64), end: (u64, u64), text: &str) -> Value {
        json!({
            "range": {
                "start": { "line": start.0, "character": start.1 },
                "end": { "line": end.0, "character": end.1 },
            },
            "newText": text,
        })
    }

    #[test]
    fn positions_count_utf16_units() {
        let text = "ab\n日本語 x\n😀!\r\nend";
        assert_eq!(position_offset(text, 0, 1), 1);
        assert_eq!(position_offset(text, 1, 2), 3 + 6, "two characters of three bytes each");
        assert_eq!(position_offset(text, 2, 2), 15 + 4, "an emoji is two UTF-16 units");
        assert_eq!(
            position_offset(text, 2, 99),
            15 + 5,
            "past the line's end stops before its CR LF"
        );
        assert_eq!(position_offset(text, 9, 0), text.len());
        for offset in [0, 1, 3, 9, 15, 19, text.len()] {
            let (line, character) = offset_position(text, offset);
            assert_eq!(position_offset(text, line, character), offset, "offset {offset}");
        }
        assert_eq!(offset_position(text, 19), (2, 2));
    }

    #[test]
    fn edits_are_applied_whatever_order_they_come_in() {
        let text = "fn  a( ){\n}\n";
        let edits = json!([
            edit((0, 2), (0, 4), " "),
            edit((0, 6), (0, 7), ""),
            edit((0, 8), (0, 8), " "),
            edit((1, 1), (1, 1), "\n// end"),
        ]);
        assert_eq!(apply_text_edits(text, &edits).unwrap(), "fn a() {\n}\n// end\n");
        let reversed = Value::Array(edits.as_array().unwrap().iter().rev().cloned().collect());
        assert_eq!(apply_text_edits(text, &reversed).unwrap(), "fn a() {\n}\n// end\n");
        // Two inserts at one point keep their order.
        let together = json!([edit((0, 0), (0, 0), "a"), edit((0, 0), (0, 0), "b")]);
        assert_eq!(apply_text_edits("c", &together).unwrap(), "abc");
        // A whole-document replacement, as some servers send.
        let whole = json!([edit((0, 0), (99, 0), "new\n")]);
        assert_eq!(apply_text_edits(text, &whole).unwrap(), "new\n");
        assert_eq!(apply_text_edits(text, &json!([])).unwrap(), text);
    }

    #[test]
    fn edits_that_make_no_sense_change_nothing() {
        let overlapping = json!([edit((0, 0), (0, 3), "x"), edit((0, 2), (0, 4), "y")]);
        assert_eq!(apply_text_edits("abcdef", &overlapping), None);
        assert_eq!(apply_text_edits("abc", &json!(null)), None);
        assert_eq!(apply_text_edits("abc", &json!([{ "range": {}, "newText": "x" }])), None);
        assert_eq!(apply_text_edits("abc", &json!([edit((0, 2), (0, 1), "x")])), None);
    }

    #[test]
    fn an_edit_that_ends_inside_a_character_is_no_edit() {
        // The emoji is UTF-16 units 2 and 3: column 3 is inside it.
        let text = "a 😀 b\nnext\n";
        assert_eq!(edit_offset(text, 0, 2), Some(2));
        assert_eq!(edit_offset(text, 0, 3), None);
        assert_eq!(edit_offset(text, 0, 4), Some(6));
        assert_eq!(position_offset(text, 0, 3), 6, "to go there, its end will do");
        // Past a line's end, or the text's, is still the end.
        assert_eq!(edit_offset(text, 0, 99), Some(8));
        assert_eq!(edit_offset(text, 9, 0), Some(text.len()));
        assert_eq!(edit_offset("😀", 0, 1), None, "inside the last character of a line");
        assert_eq!(edit_offset("😀", 0, 2), Some(4));
        // Rounded forward, these would change ` b` and leave the emoji.
        for (from, to) in [(3, 6), (2, 3), (3, 3)] {
            let inside = json!([edit((0, from), (0, to), "x")]);
            assert_eq!(apply_text_edits(text, &inside), None, "{from}..{to}");
        }
        // One bad edit among good ones: nothing is changed.
        let mixed = json!([edit((1, 0), (1, 4), "last"), edit((0, 0), (0, 3), "x")]);
        assert_eq!(apply_text_edits(text, &mixed), None);
        let whole = json!([edit((0, 2), (0, 4), "x")]);
        assert_eq!(apply_text_edits(text, &whole).unwrap(), "a x b\nnext\n");
    }

    #[test]
    fn formatting_capability() {
        assert!(advertises_formatting(&json!({ "documentFormattingProvider": true }), false));
        assert!(advertises_formatting(&json!({ "documentFormattingProvider": {} }), false));
        assert!(!advertises_formatting(&json!({ "documentFormattingProvider": false }), false));
        assert!(!advertises_formatting(&json!({ "documentFormattingProvider": true }), true));
        assert!(advertises_formatting(
            &json!({ "documentRangeFormattingProvider": { "x": 1 } }),
            true
        ));
        assert!(!advertises_formatting(&json!({}), false));
    }

    #[test]
    fn cursor_follows_text_edits() {
        // Spaces inserted before cursor on type: cursor stays after `;`.
        let text = "let x=1;";
        let edits = json!([edit((0, 5), (0, 5), " "), edit((0, 6), (0, 6), " ")]);
        let (out, cursor) = apply_text_edits_with_cursor(text, &edits, text.len()).unwrap();
        assert_eq!(out, "let x = 1;");
        assert_eq!(cursor, out.len());

        // Indentation inserted at the cursor after a newline: cursor lands after it.
        let text = "{\n";
        let edits = json!([edit((1, 0), (1, 0), "    ")]);
        let (out, cursor) = apply_text_edits_with_cursor(text, &edits, 2).unwrap();
        assert_eq!(out, "{\n    ");
        assert_eq!(cursor, 6);

        // Whole-document edit keeps the cursor next to the same characters.
        let text = "let x=1;\nmore\n";
        let whole = json!([edit((0, 0), (2, 0), "let x = 1;\nmore\n")]);
        let (out, cursor) = apply_text_edits_with_cursor(text, &whole, 8).unwrap();
        assert_eq!(out, "let x = 1;\nmore\n");
        assert_eq!(&out[..cursor], "let x = 1;");

        // Trailing spaces deleted after the cursor leave the cursor untouched.
        let text = "x   \n";
        let trim = json!([edit((0, 1), (0, 4), "")]);
        let (out, cursor) = apply_text_edits_with_cursor(text, &trim, 1).unwrap();
        assert_eq!(out, "x\n");
        assert_eq!(cursor, 1);
    }
}
