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

/// One minimal byte replacement `(old_start..old_end, new_len)` in the
/// pre-edit text, used to map live cursor and selection offsets across edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EditHunk {
    pub old_start: usize,
    pub old_end: usize,
    pub new_len: usize,
}

/// Apply `TextEdit[]` to `text`. `None` if the answer is not a list of
/// edits, two of them overlap, or one starts or ends inside a character,
/// in which case nothing should be changed.
pub fn apply_text_edits(text: &str, edits: &Value) -> Option<String> {
    apply_text_edits_with_hunks(text, edits).map(|(out, _)| out)
}

/// As [`apply_text_edits`], and also returns minimal changed [`EditHunk`]s
/// sorted ascending by `old_start` so any live caret or selection in `text`
/// can be mapped into the edited text.
pub fn apply_text_edits_with_hunks(text: &str, edits: &Value) -> Option<(String, Vec<EditHunk>)> {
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
    let mut limit = text.len();
    let mut hunks_rev: Vec<Vec<EditHunk>> = Vec::with_capacity(order.len());
    for &index in order.iter().rev() {
        let (start, end, new_text) = ranges[index];
        if end > limit {
            return None;
        }
        let hunks = diff_hunks_at(&out[start..end], new_text, start);
        out.replace_range(start..end, new_text);
        hunks_rev.push(hunks);
        limit = start;
    }
    let hunks = hunks_rev.into_iter().rev().flatten().collect();
    Some((out, hunks))
}

/// As [`apply_text_edits`], and also maps a byte offset (`cursor`) in `text`
/// to its corresponding byte offset in the edited text.
pub fn apply_text_edits_with_cursor(
    text: &str,
    edits: &Value,
    cursor: usize,
) -> Option<(String, usize)> {
    let (out, hunks) = apply_text_edits_with_hunks(text, edits)?;
    let mapped = map_offset(cursor.min(text.len()), &hunks);
    Some((out, mapped))
}

/// Minimal changed [`EditHunk`]s between `old` and `new`, for mapping live
/// cursor and selection offsets across a whole-text replacement.
pub fn diff_hunks(old: &str, new: &str) -> Vec<EditHunk> {
    diff_hunks_at(old, new, 0)
}

/// Map a byte offset in the pre-edit text through `hunks` (sorted ascending by
/// `old_start`) into the post-edit text.
pub fn map_offset(offset: usize, hunks: &[EditHunk]) -> usize {
    let mut shifted = offset as isize;
    for hunk in hunks {
        if offset >= hunk.old_end {
            shifted += hunk.new_len as isize - (hunk.old_end - hunk.old_start) as isize;
        } else if offset > hunk.old_start {
            // Inside a changed span: move to the end of its replacement.
            let before_delta = shifted - offset as isize;
            return ((hunk.old_start as isize + before_delta) + hunk.new_len as isize).max(0)
                as usize;
        } else {
            break;
        }
    }
    shifted.max(0) as usize
}

/// Break a single replacement `(old -> new)` starting at `base` into minimal
/// changed hunks so a cursor sitting on unchanged text inside a coarse edit
/// stays beside the same characters.
fn diff_hunks_at(old: &str, new: &str, base: usize) -> Vec<EditHunk> {
    let (t_start, t_end, t_new) = trim_common(old, new, base);
    let old_mid = &old[t_start - base..t_end - base];
    if old_mid.is_empty() && t_new.is_empty() {
        return Vec::new();
    }
    if old_mid.is_empty() || t_new.is_empty() {
        return vec![EditHunk { old_start: t_start, old_end: t_end, new_len: t_new.len() }];
    }
    // Split into tokens (word runs, whitespace runs, or single punctuation
    // chars) and match via LCS when small enough; otherwise fall back to one
    // trimmed hunk so huge diffs stay fast.
    const MAX_TOKENS: usize = 256;
    let old_tokens = tokenize(old_mid);
    let new_tokens = tokenize(t_new);
    if old_tokens.len() <= 1
        || new_tokens.len() <= 1
        || old_tokens.len() > MAX_TOKENS
        || new_tokens.len() > MAX_TOKENS
    {
        return vec![EditHunk { old_start: t_start, old_end: t_end, new_len: t_new.len() }];
    }
    let (m, n) = (old_tokens.len(), new_tokens.len());
    let mut dp = vec![0u16; (m + 1) * (n + 1)];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i * (n + 1) + j] = if old_tokens[i].2 == new_tokens[j].2 {
                dp[(i + 1) * (n + 1) + (j + 1)] + 1
            } else {
                dp[(i + 1) * (n + 1) + j].max(dp[i * (n + 1) + (j + 1)])
            };
        }
    }
    let mut hunks = Vec::new();
    let (mut i, mut j) = (0, 0);
    let (mut old_byte, mut new_byte) = (0usize, 0usize);
    while i < m && j < n {
        if old_tokens[i].2 == new_tokens[j].2 {
            let hunk_old_end = old_tokens[i].0;
            let hunk_new_end = new_tokens[j].0;
            if hunk_old_end > old_byte || hunk_new_end > new_byte {
                hunks.push(EditHunk {
                    old_start: t_start + old_byte,
                    old_end: t_start + hunk_old_end,
                    new_len: hunk_new_end - new_byte,
                });
            }
            old_byte = old_tokens[i].1;
            new_byte = new_tokens[j].1;
            i += 1;
            j += 1;
        } else if dp[(i + 1) * (n + 1) + j] >= dp[i * (n + 1) + (j + 1)] {
            i += 1;
        } else {
            j += 1;
        }
    }
    if old_mid.len() > old_byte || t_new.len() > new_byte {
        hunks.push(EditHunk {
            old_start: t_start + old_byte,
            old_end: t_start + old_mid.len(),
            new_len: t_new.len() - new_byte,
        });
    }
    hunks
}

/// Partition `text` into `(start_byte, end_byte, slice)` tokens: identifier
/// runs, whitespace runs, or individual punctuation characters.
fn tokenize(text: &str) -> Vec<(usize, usize, &str)> {
    #[derive(PartialEq, Eq)]
    enum Kind {
        Word,
        Space,
        Other,
    }
    let kind_of = |c: char| {
        if c.is_alphanumeric() || c == '_' {
            Kind::Word
        } else if c.is_whitespace() {
            Kind::Space
        } else {
            Kind::Other
        }
    };
    let mut out = Vec::new();
    let mut iter = text.char_indices().peekable();
    while let Some((start, c)) = iter.next() {
        let kind = kind_of(c);
        let mut end = start + c.len_utf8();
        if kind != Kind::Other {
            while let Some(&(next_at, next_c)) = iter.peek() {
                if kind_of(next_c) != kind {
                    break;
                }
                end = next_at + next_c.len_utf8();
                iter.next();
            }
        }
        out.push((start, end, &text[start..end]));
    }
    out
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

        // Coarse whole-line edit with two separated changes keeps a cursor on
        // untouched text between them in place.
        let text = "let a=1; let b=2;";
        let coarse = json!([edit((0, 0), (0, 17), "let a = 1; let b = 2;")]);
        let b_offset = text.find("b=").unwrap();
        let (out, cursor) = apply_text_edits_with_cursor(text, &coarse, b_offset).unwrap();
        assert_eq!(out, "let a = 1; let b = 2;");
        assert_eq!(&out[cursor..cursor + 2], "b ");
    }
}
