//! Taking secrets out of text that is shown to people, logged or given to an
//! agent.
//!
//! A server or Claude can repeat a secret broken up: with a color code in it,
//! or over two lines. Cleaning the text first does not help. Escape sequences
//! are stripped in more than one way (`strip_terminal_escapes` and
//! `sanitize_terminal_text` differ), and each can join a secret that was
//! split, or take a piece of one so that the rest no longer matches. So the
//! text stays as it is, and a secret is looked for with anything in it that one
//! of them, or a reader, would skip. What is around it is not touched: messages
//! are also read for what went wrong.
//!
//! The token of a `Bearer` header need not be a secret Tempest knows of. What is
//! one can only be told from how the text reads, so each of those that strip it
//! is asked: see [`Read`].
//!
//! A secret can come back encoded as well: as JSON, or as it was sent in a
//! form. That is looked for in a [`View`] of the text, which knows where in the
//! text each of its characters is from. Everything is found first, in the text
//! as it came, and then taken out together: taking out one thing can hide the
//! next.

use std::ops::Range;

use tempest_core::browser::snapshot::strip_next;
use tempest_core::issue::{one_line_next, sanitize_next};

pub(crate) const REDACTED: &str = "[REDACTED]";

/// From how many characters on a secret is also found over two lines, or with
/// a piece of it taken for part of an escape sequence. A shorter one could be
/// found in text that has nothing to do with it.
const LONG: usize = 8;

/// How many times over a secret can be encoded and still be found: JSON can be
/// quoted in JSON.
const LEVELS: usize = 3;

/// How white space or Markdown quoting between pieces of a long secret is
/// bridged.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fold {
    /// Only line breaks (raw text from a tracker).
    None,
    /// Plain spaces too (text already folded with `one_line`).
    Spaces,
    /// Spaces and Markdown blockquote markers (`> `) after line breaks (saved
    /// agent prompts formatted by `issue_agent_prompt` / `quote_lines`).
    Prompt,
}

/// `text` without `secrets`, whole, broken up or written as JSON.
pub(crate) fn redact<'a>(text: &str, secrets: impl IntoIterator<Item = &'a str>) -> String {
    without(text, find_all(&views(text, &[json_escape]), secrets, Fold::None))
}

/// As [`redact`], for text that was already folded to one line (`one_line`
/// turns line breaks into spaces, so a long secret split over two lines now
/// has spaces in the middle).
pub(crate) fn redact_folded<'a>(text: &str, secrets: impl IntoIterator<Item = &'a str>) -> String {
    without(text, find_all(&views(text, &[json_escape]), secrets, Fold::Spaces))
}

/// As [`redact_folded`], also bridging `>` blockquote markers after line breaks
/// in saved agent prompts.
pub(crate) fn redact_prompt<'a>(text: &str, secrets: impl IntoIterator<Item = &'a str>) -> String {
    without(text, find_all(&views(text, &[json_escape]), secrets, Fold::Prompt))
}

/// As [`redact`], for `secrets` that were sent in a form: also as they are
/// encoded there.
pub(crate) fn redact_sent_in_form(text: &str, secrets: &[&str]) -> String {
    let views = views(text, &[json_escape, percent_escape]);
    let mut found = find_all(&views, secrets.iter().copied(), Fold::None);
    // A form has `+` for a space. A `+` of the secret's own can be left as it
    // is by others, so the views do not take it for a space.
    for secret in secrets.iter().filter(|secret| secret.contains(' ')) {
        found.extend(find_all(&views, [secret.replace(' ', "+").as_str()], Fold::None));
    }
    without(text, found)
}

/// As [`redact`], and without the tokens of `Bearer` headers, which need not be
/// secrets Tempest knows of.
pub(crate) fn redact_with_bearer_tokens<'a>(
    text: &str,
    secrets: impl IntoIterator<Item = &'a str>,
) -> String {
    let views = views(text, &[json_escape]);
    let known = merged(find_all(&views, secrets, Fold::None));
    let mut found = known.clone();
    for view in &views {
        for read in READERS {
            let tokens = find_bearer_tokens(view, &known, read);
            found.extend(tokens.into_iter().map(|range| view.origin(range)));
        }
    }
    without(text, found)
}

/// `text` with everything in `found` taken out.
fn without(text: &str, found: Vec<Range<usize>>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for range in merged(found) {
        out.push_str(&text[at..range.start]);
        out.push_str(REDACTED);
        at = range.end;
    }
    out.push_str(&text[at..]);
    out
}

/// `found` in order, with those that overlap as one.
fn merged(mut found: Vec<Range<usize>>) -> Vec<Range<usize>> {
    found.sort_by_key(|range| range.start);
    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in found {
        match merged.last_mut() {
            Some(last) if range.start < last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    merged
}

/// Where `secrets` are in the text `views` are of.
fn find_all<'a>(
    views: &[View],
    secrets: impl IntoIterator<Item = &'a str>,
    fold: Fold,
) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    for secret in secrets {
        for view in views {
            found
                .extend(find(&view.text, secret, fold).into_iter().map(|range| view.origin(range)));
        }
    }
    found
}

/// A text as it reads once decoded.
struct View {
    text: String,
    /// Where each byte of it is from, and at the end the length of the
    /// original. For all bytes of a character that is where the character, or
    /// what stood for it, starts.
    origins: Vec<usize>,
}

/// The character an escape at the start of a text stands for, and the length
/// of the escape. `None` if there is none.
type Decode = fn(&str) -> Option<(char, usize)>;

impl View {
    fn origin(&self, range: Range<usize>) -> Range<usize> {
        self.origins[range.start]..self.origins[range.end]
    }

    /// Where what is at `at` ends, if it is in one of `known`: ranges of the
    /// original, in order.
    fn end_of_known(&self, at: usize, known: &[Range<usize>]) -> Option<usize> {
        let origin = self.origins[at];
        let range = known.get(known.partition_point(|range| range.end <= origin))?;
        (range.start <= origin)
            .then(|| at + self.origins[at..].partition_point(|origin| *origin < range.end))
    }

    /// This decoded (once more). `None` if there is nothing to decode.
    fn decoded(&self, decode: Decode) -> Option<Self> {
        let mut view = Self { text: String::new(), origins: Vec::new() };
        let mut at = 0;
        let mut changed = false;
        while let Some(c) = self.text[at..].chars().next() {
            let escape = decode(&self.text[at..]);
            changed |= escape.is_some();
            let (c, len) = escape.unwrap_or((c, c.len_utf8()));
            view.text.push(c);
            view.origins.resize(view.text.len(), self.origins[at]);
            at += len;
        }
        view.origins.push(self.origins[at]);
        changed.then_some(view)
    }
}

/// `text` as it is, and as it reads decoded: up to [`LEVELS`] times with each of
/// `decoders`, one kind after the other.
fn views(text: &str, decoders: &[Decode]) -> Vec<View> {
    let mut views = vec![View { text: text.to_owned(), origins: (0..=text.len()).collect() }];
    for decode in decoders {
        for encoded in 0..views.len() {
            let mut last = encoded;
            for _ in 0..LEVELS {
                let Some(view) = views[last].decoded(*decode) else { break };
                views.push(view);
                last = views.len() - 1;
            }
        }
    }
    views
}

/// `\n`, `\"`, `\u001b` and others, as in a JSON string.
fn json_escape(text: &str) -> Option<(char, usize)> {
    let rest = text.strip_prefix('\\')?;
    let c = match rest.chars().next()? {
        c @ ('"' | '\\' | '/') => c,
        'b' => '\u{8}',
        'f' => '\u{c}',
        'n' => '\n',
        'r' => '\r',
        't' => '\t',
        'u' => {
            let unit = |text: &str| {
                let digits = text.strip_prefix("\\u")?.get(..4)?;
                let is_hex = digits.bytes().all(|b| b.is_ascii_hexdigit());
                is_hex.then(|| u16::from_str_radix(digits, 16).ok())?
            };
            let first = unit(text)?;
            // One outside the basic plane is written as two.
            let units = [first, unit(&text[6..]).unwrap_or(0)];
            let c = char::decode_utf16(units).next()?.ok()?;
            return Some((c, 6 * c.len_utf16()));
        }
        _ => return None,
    };
    Some((c, 2))
}

/// `%2B` and others, as in a form or an address.
fn percent_escape(text: &str) -> Option<(char, usize)> {
    let mut bytes = Vec::new();
    // A character outside ASCII is written as up to four.
    while bytes.len() < 4 {
        let digits = text.get(3 * bytes.len()..)?.strip_prefix('%')?.get(..2)?;
        if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        bytes.push(u8::from_str_radix(digits, 16).ok()?);
        if let Ok(decoded) = std::str::from_utf8(&bytes) {
            return Some((decoded.chars().next()?, 3 * bytes.len()));
        }
    }
    None
}

/// Where in an escape sequence the text is.
#[derive(Clone, Copy, PartialEq)]
enum Escape {
    Outside,
    /// After ESC.
    Started,
    /// `ESC (` and others that one more character ends, as in `ESC ( B`.
    Charset,
    /// `ESC [`: up to a letter, as in a color code.
    Csi,
    /// `ESC ]`: a link's address or a window's title.
    Osc,
    /// `ESC P` and others with text in them.
    Dcs,
}

impl Escape {
    /// Where the text can be after `c`, with `rest` to follow. Where sequences
    /// are read in more than one way, that is all of them. Empty if `c` is no
    /// part of one.
    fn after(self, c: char, rest: &str) -> &'static [Self] {
        use Escape::*;
        match (self, c) {
            // Left out by its first character alone, or with what follows.
            (Outside, '\x1b') => &[Outside, Started],
            (Outside, '\u{9b}') => &[Outside, Csi],
            (Outside, '\u{9d}') => &[Outside, Osc],
            (Outside, '\u{90}' | '\u{98}' | '\u{9e}' | '\u{9f}') => &[Outside, Dcs],
            (Outside, _) => &[],
            (Started, '[') => &[Csi],
            (Started, ']') => &[Osc],
            (Started, 'P' | 'X' | '^' | '_') => &[Dcs],
            (Started | Charset, ' '..='/') => &[Outside, Charset],
            (Started | Charset, _) => &[Outside],
            // CAN and SUB cancel a sequence.
            (Csi, '@'..='~' | '\x18' | '\x1a') => &[Outside],
            (Csi, '\x1b') => &[Csi, Started],
            (Csi, _) => &[Csi],
            // `ESC \` ends these. Another ESC may, or be part of the text.
            (Osc | Dcs, '\x1b') if rest.starts_with('\\') => &[Started],
            (Osc, '\x1b') => &[Osc, Outside, Started],
            (Dcs, '\x1b') => &[Dcs, Outside, Started],
            (Osc | Dcs, '\x18' | '\x1a') | (Osc, '\x07') => &[Outside],
            (Osc, '\u{9c}') => &[Osc, Outside],
            (Dcs, '\x07' | '\u{9c}') => &[Dcs, Outside],
            (Osc, _) => &[Osc],
            (Dcs, _) => &[Dcs],
        }
    }
}

/// What white space there was since the last character of the secret.
#[derive(Clone, Copy, PartialEq)]
enum Space {
    None,
    /// Which is only skipped if a line break follows.
    Blank,
    /// With a line break, or where the secret has white space of its own.
    Skipped,
}

/// The start of a secret, found so far.
#[derive(Clone, Copy)]
struct Partial {
    start: usize,
    /// How many of the secret's characters.
    matched: usize,
    escape: Escape,
    space: Space,
}

/// Where `secret` is in `text`.
fn find(text: &str, secret: &str, fold: Fold) -> Vec<Range<usize>> {
    // White space is a single space here, which any white space matches: line
    // endings change on the way.
    let mut wanted: Vec<char> = Vec::new();
    for c in secret.trim_matches(|c: char| c.is_whitespace() || c.is_control()).chars() {
        if c.is_whitespace() {
            if wanted.last() != Some(&' ') {
                wanted.push(' ');
            }
        } else if !c.is_control() {
            wanted.push(c);
        }
    }
    if wanted.is_empty() {
        return Vec::new();
    }
    find_chars(text, &wanted, wanted.len() >= LONG, fold, |a, b| a == b)
}

/// Where `wanted` is in `text`, going by `same` for what is the same character.
/// See [`LONG`] for `long`. `fold` controls whether spaces (`one_line`) and
/// Markdown blockquote markers (`> `) after line breaks bridge pieces of a
/// `long` secret.
fn find_chars(
    text: &str,
    wanted: &[char],
    long: bool,
    fold: Fold,
    same: fn(&char, &char) -> bool,
) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut partials: Vec<Partial> = Vec::new();
    let mut next: Vec<Partial> = Vec::new();
    for (at, c) in text.char_indices() {
        let end = at + c.len_utf8();
        partials.push(Partial {
            start: at,
            matched: 0,
            escape: Escape::Outside,
            space: Space::None,
        });
        for partial in partials.drain(..) {
            let mut go = |matched: usize, escape: Escape, space: Space| {
                let known =
                    |p: &Partial| (p.matched, p.escape, p.space) == (matched, escape, space);
                if !next.iter().any(known) {
                    next.push(Partial { start: partial.start, matched, escape, space });
                }
            };
            let Partial { matched, escape, space, .. } = partial;
            // `ESC E` is a line break too.
            let next_line = escape == Escape::Started && c == 'E';
            let breaks = is_line_break(c) || next_line || (fold != Fold::None && c.is_whitespace());

            // It goes on here.
            let want = wanted[matched];
            let readable = match escape {
                Escape::Outside => true,
                Escape::Started | Escape::Charset | Escape::Csi => long,
                Escape::Osc | Escape::Dcs => false,
            };
            let blank = c.is_whitespace() && readable || next_line;
            if (same(&want, &c) && readable || want == ' ' && blank) && space != Space::Blank {
                if matched + 1 == wanted.len() {
                    found.push(partial.start..end);
                } else {
                    let space = if want == ' ' { Space::Skipped } else { Space::None };
                    go(matched + 1, Escape::Outside, space);
                }
            }
            if matched == 0 {
                continue;
            }

            // Or this is something in the middle of it.
            let past_break = if breaks && long { Space::Skipped } else { space };
            let states = escape.after(c, &text[end..]);
            for state in states {
                go(matched, *state, if *state == Escape::Outside { past_break } else { space });
            }
            if escape == Escape::Started && long {
                // Only the start of a sequence, with a piece of the secret next.
                go(matched, Escape::Outside, past_break);
            }
            if states.is_empty() {
                if c.is_whitespace() && (space == Space::Skipped || long) {
                    let blank = if space == Space::Skipped { space } else { Space::Blank };
                    go(matched, escape, if breaks { Space::Skipped } else { blank });
                } else if fold == Fold::Prompt && long && space == Space::Skipped && c == '>' {
                    go(matched, escape, Space::Skipped);
                } else if c.is_control() && !matches!(c, '\n' | '\t') {
                    go(matched, escape, space);
                }
            }
        }
        std::mem::swap(&mut partials, &mut next);
    }
    found
}

fn is_line_break(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

/// How the start of a text is read: how long the character or escape sequence
/// there is, and the character that is left of it.
type Read = fn(&str) -> (usize, Option<char>);

/// The text as it is, and as it is for the command line, in a prompt and in a
/// line of the app. These read escape sequences each in their own way, and what
/// is a token can depend on it, so tokens are looked for in each of them.
const READERS: [Read; 4] = [read_next, strip_next, sanitize_next, one_line_next];

/// Where the tokens of `Bearer` headers are in `view`, going by `read`. A secret
/// in `known` (see [`View::end_of_known`]) does not end a token, whatever is in
/// it.
fn find_bearer_tokens(view: &View, known: &[Range<usize>], read: Read) -> Vec<Range<usize>> {
    let text = view.text.as_str();
    let mut found: Vec<Range<usize>> = Vec::new();
    // Broken up, the word is hardly anything else, however short it is.
    let word = ['b', 'e', 'a', 'r', 'e', 'r'];
    for header in find_chars(text, &word, true, Fold::None, char::eq_ignore_ascii_case) {
        let gap = Gap::before(&text[header.end..], read);
        if gap.len == 0 {
            continue;
        }
        let quotes = header.end + gap.len;
        let start = quotes + opening_quotes_len(&text[quotes..], read);
        if found.last().is_some_and(|last| start < last.end) {
            // In a token that has the word in it.
            continue;
        }
        let mut token = Token::at(view, start, known, read);
        let mut at = start + token.len;
        // After a quote there can also be what follows the word in quotes
        // (`"Bearer ": no`), or a message.
        let is_said = start > quotes
            && (!token.shown.contains(char::is_alphanumeric)
                || text[at..].starts_with(char::is_whitespace) && !token.looks_like_one());
        if token.len == 0 || is_said || gap.has_break && !token.looks_like_one() {
            continue;
        }
        // One too long for its line goes on in the next.
        while token.looks_like_one() {
            let gap = Gap::before(&text[at..], read);
            token = Token::at(view, at + gap.len, known, read);
            if !gap.has_break || !token.looks_like_one() {
                break;
            }
            at += gap.len + token.len;
        }
        found.push(start..at);
    }
    found
}

/// How long what `text` starts with is up to the last quote before a token,
/// as in `"`, `\'` or `("`, with any escape sequences. 0 if there is no quote:
/// an escape sequence right before the token can have a piece of it.
fn opening_quotes_len(text: &str, read: Read) -> usize {
    let mut len = 0;
    let mut at = 0;
    while at < text.len() {
        let (read, c) = read(&text[at..]);
        at += read;
        match c {
            Some('"' | '\'') => len = at,
            Some('\\' | '(' | '[' | '{' | '<') | None => {}
            Some(_) => break,
        }
    }
    len
}

/// What is before a token, up to the last white space. An escape sequence right
/// before the token is not in it: it can have a piece of the token.
#[derive(Default)]
struct Gap {
    len: usize,
    has_break: bool,
}

impl Gap {
    fn before(text: &str, read: Read) -> Self {
        let mut gap = Self::default();
        let mut at = 0;
        while at < text.len() {
            let (read, c) = read(&text[at..]);
            at += read;
            match c {
                Some(c) if c.is_whitespace() => {
                    gap.len = at;
                    gap.has_break |= is_line_break(c);
                }
                Some(_) => break,
                None => {}
            }
        }
        gap
    }
}

/// A token, or a word where one could be.
struct Token {
    /// Of the text, with the escape sequences in it.
    len: usize,
    /// Without them.
    shown: String,
}

impl Token {
    /// The one at `start` in `view`, with any of `known` in it.
    fn at(view: &View, start: usize, known: &[Range<usize>], read: Read) -> Self {
        let text = view.text.as_str();
        let mut token = Self { len: 0, shown: String::new() };
        let mut at = start;
        while at < text.len() {
            let (read, c) = read(&text[at..]);
            let end = if let Some(end) = view.end_of_known(at, known) {
                end
            } else if c.is_none() {
                at += read;
                continue;
            } else if c == Some('\\') {
                let rest = text[at..].trim_start_matches('\\');
                if rest.starts_with(['"', '\'']) {
                    // A quote in a string.
                    break;
                }
                text.len() - rest.len()
            } else if c.is_some_and(|c| {
                c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ')' | '}' | ';')
            }) {
                break;
            } else {
                at + read
            };
            token.shown.push_str(&text[at..end]);
            at = end;
            token.len = at - start;
        }
        token
    }

    /// Whether this is more likely a token than a word of a message or an
    /// address. On another line than `Bearer`, it can be any of them, and a
    /// message is read for what it says (`not found`).
    fn looks_like_one(&self) -> bool {
        let has_digit = self.shown.contains(|c: char| c.is_ascii_digit());
        (has_digit && self.shown.len() >= LONG || self.shown.len() >= 20)
            && !self.shown.contains("://")
    }
}

/// Reads what is stripped as something that was meant to be: a code only up to
/// what does not belong in one, and what does not end only as its start.
fn read_next(text: &str) -> (usize, Option<char>) {
    match escape_len(text) {
        0 => {
            let c = text.chars().next();
            (c.map_or(0, char::len_utf8), c)
        }
        len => (len, None),
    }
}

/// How long the escape sequence or control character is that `text` starts
/// with. 0 for anything else, white space included.
fn escape_len(text: &str) -> usize {
    let after = |starts: &[&str]| starts.iter().find_map(|start| text.strip_prefix(start));
    if let Some(rest) = after(&["\x1b[", "\u{9b}"]) {
        let end = rest.trim_start_matches(|c| (' '..='?').contains(&c));
        return text.len() - end.strip_prefix(|c| ('@'..='~').contains(&c)).unwrap_or(end).len();
    }
    let texts = ["\x1b]", "\x1bP", "\x1bX", "\x1b^", "\x1b_"];
    let c1_texts = ["\u{90}", "\u{98}", "\u{9d}", "\u{9e}", "\u{9f}"];
    if let Some(rest) = after(&texts).or_else(|| after(&c1_texts)) {
        let ends = ["\x07", "\u{9c}", "\x1b\\", "\x18", "\x1a"];
        let end = ends.into_iter().filter_map(|end| Some(rest.find(end)? + end.len())).min();
        // One that does not end is only what it starts with.
        return text.len() - rest.len() + end.unwrap_or(0);
    }
    if let Some(rest) = text.strip_prefix('\x1b') {
        let end = rest.trim_start_matches(|c| ('!'..='/').contains(&c));
        return text.len() - end.strip_prefix(|c: char| c.is_ascii_graphic()).unwrap_or(end).len();
    }
    text.chars().next().filter(|c| c.is_control() && !c.is_whitespace()).map_or(0, char::len_utf8)
}

#[cfg(test)]
mod tests {
    use tempest_core::browser::snapshot::strip_terminal_escapes;
    use tempest_core::issue::one_line;

    use super::*;

    /// Issue text as it is in a prompt.
    fn sanitize_issue_text(text: &str) -> String {
        let mut at = 0;
        let next = || {
            let (len, kept) = sanitize_next(text.get(at..).filter(|rest| !rest.is_empty())?);
            at += len;
            Some(kept)
        };
        std::iter::from_fn(next).flatten().collect()
    }

    /// What can be in a secret that something which strips escape sequences
    /// takes out, joining what is around it.
    const STRIPPED: &[&str] = &[
        "\x1b[0m",
        "\x1b[38;5;1m\x1b[1m",
        "\u{9b}0m",
        "\x1b]8;;https://example.test/a\x1b\\",
        "\x1b]0;title\x07",
        "\x1bPdata\x1b\\",
        "\x1bPda\x07ta\x1b\\",
        "\x1b]0;title\x18",
        "\x1bPdata\x1a",
        "\x1b[38;5\x18",
        "\u{9d}0;title\u{9c}",
        "\x1b]0;title\x1b7",
        "\x1b(B",
        "\x1b$(D",
        "\x1b(P",
        "\x1b7",
        "\x1b",
        "\x1b\x1b",
        "\0",
        "\r",
        "\u{85}",
    ];

    #[test]
    fn a_secret_with_anything_in_it_that_is_stripped_is_found_whole() {
        for secret in ["ptk_demo1234", "pa55"] {
            for (at, _) in secret.char_indices().skip(1) {
                let (head, tail) = secret.split_at(at);
                for between in STRIPPED {
                    let text = format!("\x1b[31mno {head}{between}{tail}\x1b[0m\nnot found");
                    assert_eq!(
                        redact(&text, [secret]),
                        "\x1b[31mno [REDACTED]\x1b[0m\nnot found",
                        "{text:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_piece_taken_for_part_of_an_escape_sequence_does_not_hide_the_rest() {
        for text in
            ["ptk_\x1b[demo1234", "ptk_\x1b[0;demo1234", "ptk_\x1b]demo1234", "\x1b[ptk_demo1234"]
        {
            let cleaned = redact(text, ["ptk_demo1234"]);
            for shown in [strip_terminal_escapes(&cleaned), one_line(&cleaned)] {
                assert!(
                    !shown.contains("emo1234") && !shown.contains("tk_"),
                    "{text:?}: {shown:?}"
                );
            }
        }
    }

    #[test]
    fn a_secret_over_several_lines_is_found() {
        for (text, secret) in [
            ("ptk_\ndemo1234", "ptk_demo1234"),
            ("ptk_ \r\n\x1b[2m  demo1234", "ptk_demo1234"),
            ("one\r\ntwo\r\nthree", "one\ntwo\nthree\n"),
            ("one\ntwo\nthree", "one\r\ntwo\r\nthree"),
            ("one\r\n  two\r\n  three", "one\ntwo\nthree"),
            ("correct\nhorse", "correct horse"),
            ("a\r\nb", "a\nb"),
            ("correct\x1bEhorse", "correct horse"),
            ("a\x1bEb", "a b"),
            ("ptk_\x1bE  demo1234", "ptk_demo1234"),
        ] {
            assert_eq!(redact(text, [secret]), "[REDACTED]", "{text:?}");
        }
    }

    #[test]
    fn text_that_only_resembles_a_secret_stays() {
        for (text, secret) in [
            ("ptk_ demo1234", "ptk_demo1234"),
            ("ptk_\tdemo1234", "ptk_demo1234"),
            ("ptk_\ndemo123", "ptk_demo1234"),
            // Too short to look for over two lines, or inside a sequence.
            ("issue is\nnot found", "sn"),
            ("1\x1b[2mfound", "12"),
            // Between two sequences rather than in one.
            ("ptk_\x1b]8;;a\x1b\\Issue not found: demo1234", "ptk_demo1234"),
            ("ptk_\x1b]8;;a\x1b\\link\x1b]8;;\x1b\\demo1234", "ptk_demo1234"),
            ("ptk_\x1b]8;;a\x07link\x1b]8;;\x07demo1234", "ptk_demo1234"),
            ("correct\x1b]8;;a\nhorse", "correct horse"),
            ("anything", ""),
            ("anything", " \n"),
        ] {
            assert_eq!(redact(text, [secret]), text, "{secret:?}");
        }
        // Folded text (`one_line`) turns line breaks into spaces, so
        // `redact_folded` bridges spaces for long secrets while leaving
        // surrounding words intact.
        assert_eq!(
            redact_folded("issue TEM-9 ptk_ demo1234: busy", ["ptk_demo1234"]),
            "issue TEM-9 [REDACTED]: busy"
        );
        assert_eq!(redact_folded("issue is not found", ["sn"]), "issue is not found");
        // Saved prompts also have Markdown blockquote markers (`> `) inserted
        // at the start of quoted lines (`quote_lines`).
        assert_eq!(
            redact_prompt("> ptk_Demo\n> Value123\n> ok", ["ptk_DemoValue123"]),
            "> [REDACTED]\n> ok"
        );
        assert_eq!(
            redact_prompt("Title: ptk_Demo Value123", ["ptk_DemoValue123"]),
            "Title: [REDACTED]"
        );
    }

    #[test]
    fn secrets_that_overlap_are_taken_out_whole() {
        assert_eq!(redact("no abcdef.", ["cdef", "abcd"]), "no [REDACTED].");
        assert_eq!(redact("no RED or abcd", ["abcd", "RED"]), "no [REDACTED] or [REDACTED]");
    }

    #[test]
    fn bearer_tokens_are_found_across_lines_and_escape_sequences() {
        for (text, shown) in [
            ("Bearer abc, bearer  def", "Bearer [REDACTED], bearer  [REDACTED]"),
            ("Bearer\nother-token-123\nno", "Bearer\n[REDACTED]\nno"),
            ("Bearer \r\n\tother-token-123: no", "Bearer \r\n\t[REDACTED] no"),
            ("\x1b[1mBearer\x1b[0m abc\x1b[0m no", "\x1b[1mBearer\x1b[0m [REDACTED]\x1b[0m no"),
            // The code has a character in it that would end a token.
            ("Bearer abc\x1b[38;5;1mdef no", "Bearer [REDACTED] no"),
            ("Bearer abc\u{9b}1;2mdef no", "Bearer [REDACTED] no"),
            ("Bearer abc\x1b]0;a title\x18def no", "Bearer [REDACTED] no"),
            ("Bearer abc\x1bPa, b\x1adef no", "Bearer [REDACTED] no"),
            ("Bearer abc\x1b[1;2\x18def no", "Bearer [REDACTED] no"),
            // A BEL that only some take for the end.
            ("Bearer\x1bPa\x07b\x18 demo-token no", "Bearer\x1bPa\x07b\x18 [REDACTED] no"),
            ("Bearer abc\x1bPa\x07 b\x1b\\def no", "Bearer [REDACTED] no"),
            ("Bearer abc\x1bPa\x07def b\x18 no", "Bearer [REDACTED] b\x18 no"),
            // Something in a code that does not belong there.
            ("Bearer\x1b[3\x002\x18 demo-token no", "Bearer\x1b[3\x002\x18 [REDACTED] no"),
            ("Bearer abc\x1b[3\n1mdef no", "Bearer [REDACTED] no"),
            ("Bearer\x1b[3\ndemo-token-123 no", "Bearer\x1b[3\n[REDACTED] no"),
            (
                "Bearer abc\u{9d}0;title\u{9c} failed: no file.\x07Retry",
                "Bearer [REDACTED]\u{9d}0;title\u{9c} failed: no file.\x07Retry",
            ),
            // Read as an end or a start by some, and not by others.
            (
                "Bearer\x1b]0;t\x1b demo-token\x07 no",
                "Bearer\x1b]0;t\x1b [REDACTED]\x07 [REDACTED]",
            ),
            ("Bearer\x1b\u{9d} demo-token x\x07", "Bearer\x1b\u{9d} [REDACTED] x\x07"),
            ("Bearer\x1b\u{9b} demo-token no", "Bearer\x1b\u{9b} [REDACTED] no"),
            ("Bearer abc\x1b Gdef no", "Bearer [REDACTED] no"),
            // Not even the word is whole then, but it is in the text.
            ("\x1b[Bearer abc\x1b[3\n1mdef no", "\x1b[Bearer [REDACTED] no"),
            (
                "\x1b[Bearer\x1b[3\x002\x18 demo-token no",
                "\x1b[Bearer\x1b[3\x002\x18 [REDACTED] no",
            ),
            // ESC E is a line break for some.
            ("Bearer\x1bEdemo-token-123 no", "Bearer\x1bE[REDACTED] no"),
            // A line break that some drop.
            ("Bearer\u{85} abcdefgh no", "Bearer\u{85} [REDACTED] no"),
            ("Missing bearer\u{85}Issue not found", "Missing bearer\u{85}Issue not found"),
            // Taken for the end of a code, the first letter is still the token's.
            ("Bearer \x1b[abcdef no", "Bearer [REDACTED] no"),
            // One of more than one line.
            ("Bearer\nabcdefgh1234\nijklmnop5678\nno", "Bearer\n[REDACTED]\nno"),
            // Nothing that is said about one.
            ("Missing bearer\nIssue not found", "Missing bearer\nIssue not found"),
            ("No bearer\nhttps://example.test/1", "No bearer\nhttps://example.test/1"),
            ("Bearer abc123def\nnot found", "Bearer [REDACTED]\nnot found"),
            ("The bearer\x1b[0m.", "The bearer\x1b[0m."),
            ("bearer", "bearer"),
            // The word itself broken up.
            ("Bea\x1b[0mrer demo-token-12345 no", "Bea\x1b[0mrer [REDACTED] no"),
            ("BEA\x1b]0;title\x07RER abc no", "BEA\x1b]0;title\x07RER [REDACTED] no"),
            ("Bea\nrer abc no", "Bea\nrer [REDACTED] no"),
            // In quotes.
            ("Bearer \"demo-token-12345\" no", "Bearer \"[REDACTED]\" no"),
            ("Bearer 'abc', no", "Bearer '[REDACTED]', no"),
            ("Bearer \x1b[1m\"\x1b[2mabc\x1b[0m\" no", "Bearer \x1b[1m\"[REDACTED]\x1b[0m\" no"),
            ("Bearer\n\"other-token-123\" no", "Bearer\n\"[REDACTED]\" no"),
            ("Bearer\n\"Issue\" not found", "Bearer\n\"Issue\" not found"),
            (r#"{"a":"Bearer ","b":"not found"}"#, r#"{"a":"Bearer ","b":"not found"}"#),
            // In JSON, and in JSON in that.
            (r#"{"a":"Bearer \"abc\"","b":1}"#, r#"{"a":"Bearer \"[REDACTED]\"","b":1}"#),
            (r#""{\"a\":\"Bearer \\\"abc\\\"\"}""#, r#""{\"a\":\"Bearer \\\"[REDACTED]\\\"\"}""#),
            (r"Bea\u001b[0mrer\u001b[0m abc no", r"Bea\u001b[0mrer\u001b[0m [REDACTED] no"),
            (r"Bearer\nIssue not found", r"Bearer\nIssue not found"),
            // Other quotes in quotes.
            (r"'Bearer \'abc\'' no", r"'Bearer \'[REDACTED]\'' no"),
            (r#"Bearer ("abc") no"#, r#"Bearer ("[REDACTED]") no"#),
            // A quote that ends one, and a message in quotes.
            (r#"no "Bearer ": not found"#, r#"no "Bearer ": not found"#),
            (r#"["Basic ","Bearer "]"#, r#"["Basic ","Bearer "]"#),
            (r#"No bearer "Issue not found""#, r#"No bearer "Issue not found""#),
            (r#"No bearer "not found""#, r#"No bearer "not found""#),
            // The word is in a token, or is one.
            ("Bearer bearer abc no", "Bearer [REDACTED] [REDACTED] no"),
        ] {
            assert_eq!(redact_with_bearer_tokens(text, []), shown, "{text:?}");
        }
    }

    #[test]
    fn a_bearer_token_is_found_wherever_stripping_would_show_it() {
        const PARTS: &[&str] = &[
            "",
            "x",
            "\0",
            "\x18",
            "\x1b7",
            "\x1b[31m",
            "\x1b[3\x18",
            "\x1b[3\x002\x1a",
            "\x1b[3é\n1m",
            "\u{9b}3 \x002\x18",
            "\x1b]a title\x07",
            "\x1b]a title\u{9c}",
            "\x1b]a title\x18",
            "\x1bPsome data\x1a",
            "\x1bPsome data\x1b\\",
            "\x1bPsome\x07 data\x18",
            "\u{90}some\x07 data\u{9c}",
            "\u{9d}a title\u{9c}",
            "\u{90}some data\x18",
            "\x1b]a title\x1b",
            "\x1b\u{9d}",
            "\x1b\u{9b}",
            "\x1b G",
            "\u{85}",
        ];
        // Not every one, which takes long: a step that has no factor in common
        // with how many there are leaves out no pair of them.
        let total = PARTS.len().pow(4);
        let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
        let shown_whole: usize = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .map(|worker| {
                    scope.spawn(move || {
                        let mut count = 0usize;
                        for at in (worker * 7..total).step_by(7 * workers) {
                            let part = |place| PARTS[at / PARTS.len().pow(place) % PARTS.len()];
                            let (word, before, after, token) = (part(0), part(1), part(2), part(3));
                            let text =
                                format!("Bea{word}rer{before} {after}demo-{token}token-12345 no");
                            let cleaned = redact_with_bearer_tokens(&text, []);
                            for strip in [strip_terminal_escapes, sanitize_issue_text, one_line] {
                                if strip(&text).contains("Bearer demo-token-12345") {
                                    count += 1;
                                    let shown = strip(&cleaned);
                                    assert!(
                                        !shown.contains("demo") && !shown.contains("12345"),
                                        "{text:?}: {shown:?}"
                                    );
                                }
                            }
                        }
                        count
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).sum()
        });
        assert!(shown_whole > 10_000, "{shown_whole}");
    }

    #[test]
    fn stripping_never_shows_a_bearer_token_that_was_not_found() {
        let mut random = random(211);
        let mut shown_whole = 0;
        for token in ["demo-token-12345", "abcdefgh"].into_iter().cycle().take(20_000) {
            let mut text = String::new();
            for c in format!("Bearer {token} no").chars() {
                if random(4) == 0 {
                    (0..random(6)).for_each(|_| text.push_str(BITS[random(BITS.len())]));
                }
                text.push(c);
            }
            let cleaned = redact_with_bearer_tokens(&text, []);
            // On another line, letters alone can be a word of a message, and
            // `one_line` does not tell that from a space.
            let mut strips = vec![strip_terminal_escapes, sanitize_issue_text];
            strips.extend(token.contains('1').then_some(one_line as fn(&str) -> String));
            for strip in strips {
                if strip(&text).contains(&format!("Bearer {token}")) {
                    shown_whole += 1;
                    let shown = strip(&cleaned);
                    let pieces = [&token[..4], &token[token.len() - 4..]];
                    assert!(
                        !pieces.iter().any(|piece| shown.contains(piece)),
                        "{text:?}: {shown:?}"
                    );
                }
            }
        }
        assert!(shown_whole > 1_000, "{shown_whole}");
    }

    #[test]
    fn known_secrets_and_bearer_tokens_do_not_hide_each_other() {
        for (text, secrets, shown) in [
            ("Bearer demo-token-12345 no", &["ear"][..], "B[REDACTED]er [REDACTED] no"),
            // The token ends within the secret, or the secret within the token.
            ("Bearer abc,def no", &["abc,def"], "Bearer [REDACTED] no"),
            ("Bearer abcdef no", &["abc"], "Bearer [REDACTED] no"),
            ("Bearer abc def no", &["Bearer abc def"], "[REDACTED] no"),
            // What ends a token does not in the middle of a known secret.
            ("Bearer demo;k9secretrest no", &[";k"], "Bearer [REDACTED] no"),
            ("Bearer aaaa'bb9tail-1234567 no", &["a'b"], "Bearer [REDACTED] no"),
            ("Bearer abc x,y9tail no", &["abc x,y"], "Bearer [REDACTED] no"),
            (r#"{"a":"Bearer p\"q\"9tail"}"#, &["p\"q\""], r#"{"a":"Bearer [REDACTED]"}"#),
        ] {
            assert_eq!(redact_with_bearer_tokens(text, secrets.iter().copied()), shown, "{text:?}");
        }
    }

    #[test]
    fn long_output_does_not_take_long() {
        let start = std::time::Instant::now();
        for text in
            [format!("Bearer {}", "\\".repeat(200_000)), "aaaaaaaaaaaaaa1bearer\n".repeat(10_000)]
        {
            redact_with_bearer_tokens(&text, ["ptk_demo1234"]);
        }
        // Well under a second, where going over it again and again takes many.
        assert!(start.elapsed().as_secs() < 8, "{:?}", start.elapsed());
    }

    #[test]
    fn a_secret_written_as_json_is_found() {
        let secret = "-----BEGIN KEY-----\nab\"c/d\\e\té😀\n-----END KEY-----\n";
        let json = |text: &str| serde_json::to_string(text).unwrap();
        let once = json(&format!("no {secret}"));
        let other_endings = json(&format!("no {}", secret.replace('\n', "\r\n")));
        let escaped =
            once.replace('/', "\\/").replace('é', "\\u00e9").replace('😀', "\\uD83D\\ude00");
        assert_eq!(redact(&once, [secret]), r#""no [REDACTED]\n""#);
        assert_eq!(redact(&other_endings, [secret]), r#""no [REDACTED]\r\n""#);
        assert_eq!(redact(&escaped, [secret]), r#""no [REDACTED]\n""#);
        assert_eq!(redact(&json(&once), [secret]), r#""\"no [REDACTED]\\n\"""#);
        assert_eq!(redact(r"no ptk_\u001b[0mdemo1234.", ["ptk_demo1234"]), "no [REDACTED].");
        // One that has a backslash itself, as it is.
        assert_eq!(redact(r"no C:\new\u00.", [r"C:\new\u00"]), "no [REDACTED].");
        // Nothing else changes, whether or not it is JSON.
        for text in [r"no\n\u00e9 \ud83d \u12", r"\u+123\x\", "\\é"] {
            assert_eq!(redact(text, [secret]), text);
        }
    }

    #[test]
    fn a_secret_sent_in_a_form_is_found() {
        let secret = "demo+token/42= é";
        for text in [
            "a=demo%2Btoken%2F42%3D+%C3%A9&b=%zz%",
            "a=demo%2btoken%2f42%3d%20%c3%a9&b=%zz%",
            "a=demo+token/42= é&b=%zz%",
            r"a=demo+token\/42=%20é&b=%zz%",
            "a=demo%252Btoken%252F42%253D%2B%25C3%25A9&b=%zz%",
        ] {
            assert_eq!(redact_sent_in_form(text, &[secret]), "a=[REDACTED]&b=%zz%", "{text}");
        }
        for text in ["%C3%", "%C3%28 %+1", "%é", "100%"] {
            assert_eq!(redact_sent_in_form(text, &[secret]), text);
        }
    }

    /// Pieces of escape sequences, and what else is stripped or skipped.
    const BITS: &[&str] = &[
        "\x1b", "[", "]", "(", "P", "\\", "\x07", "0", ";", "m", "B", "E", "7", "p", "a", "\r",
        "\n", " ", "\t", "\0", "\u{85}", "\u{9b}", "\u{9c}", "\u{9d}", "é", "\x18", "\x1a",
    ];

    /// Numbers below what it is given, the same ones every time.
    fn random(mut seed: u64) -> impl FnMut(usize) -> usize {
        move |below| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 33) as usize % below
        }
    }

    #[test]
    fn stripping_never_joins_a_secret_that_was_not_found() {
        let mut random = random(98);
        let mut joined = 0;
        for secret in ["ptk_demo1234", "pa55", "pa 5m"].into_iter().cycle().take(15_000) {
            let mut text = String::new();
            for c in secret.chars() {
                if random(3) == 0 {
                    (0..random(6)).for_each(|_| text.push_str(BITS[random(BITS.len())]));
                }
                match c {
                    ' ' => text.push_str([" ", "\n", "\r\n", "\x1bE", "\u{2028}", "\t"][random(6)]),
                    c => text.push(c),
                }
            }
            let cleaned = redact(&text, [secret]);
            for strip in [strip_terminal_escapes, one_line] {
                joined += usize::from(strip(&text).contains(secret));
                assert!(!strip(&cleaned).contains(secret), "{text:?}: {cleaned:?}");
            }
        }
        assert!(joined > 1_000, "{joined}");
    }
}
