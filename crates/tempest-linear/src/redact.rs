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

use std::ops::Range;

pub(crate) const REDACTED: &str = "[REDACTED]";

/// From how many characters on a secret is also found over two lines, or with
/// a piece of it taken for part of an escape sequence. A shorter one could be
/// found in text that has nothing to do with it.
const LONG: usize = 8;

/// `text` without `secrets`, whole or broken up.
pub(crate) fn redact<'a>(text: &str, secrets: impl IntoIterator<Item = &'a str>) -> String {
    let mut found: Vec<_> = secrets.into_iter().flat_map(|secret| find(text, secret)).collect();
    found.sort_by_key(|range| range.start);
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for range in found {
        if range.start >= at {
            out.push_str(&text[at..range.start]);
            out.push_str(REDACTED);
        }
        at = at.max(range.end);
    }
    out.push_str(&text[at..]);
    out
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
            (Csi, '@'..='~') => &[Outside],
            (Csi, '\x1b') => &[Csi, Started],
            (Csi, _) => &[Csi],
            // `ESC \` ends these. Another ESC may, or be part of the text.
            (Osc | Dcs, '\x1b') if rest.starts_with('\\') => &[Started],
            (Osc, '\x1b') => &[Osc, Outside, Started],
            (Dcs, '\x1b') => &[Dcs, Outside, Started],
            (Osc, '\x07') => &[Outside],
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
fn find(text: &str, secret: &str) -> Vec<Range<usize>> {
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
    let long = wanted.len() >= LONG;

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
                let same = |p: &Partial| (p.matched, p.escape, p.space) == (matched, escape, space);
                if !next.iter().any(same) {
                    next.push(Partial { start: partial.start, matched, escape, space });
                }
            };
            let Partial { matched, escape, space, .. } = partial;
            // `ESC E` is a line break too.
            let next_line = escape == Escape::Started && c == 'E';
            let breaks = is_line_break(c) || next_line;

            // It goes on here.
            let want = wanted[matched];
            let readable = match escape {
                Escape::Outside => true,
                Escape::Started | Escape::Charset | Escape::Csi => long,
                Escape::Osc | Escape::Dcs => false,
            };
            let blank = c.is_whitespace() && readable || next_line;
            if (want == c && readable || want == ' ' && blank) && space != Space::Blank {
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

/// `text` without the tokens of `Bearer` headers, which need not be secrets
/// Tempest knows of.
pub(crate) fn redact_bearer_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = find_ascii_case_insensitive(rest, "bearer") {
        let (before, after) = rest.split_at(at + "bearer".len());
        out.push_str(before);
        rest = after;
        let gap = Gap::before(rest);
        let mut token = Token::at(&rest[gap.len..]);
        if gap.len == 0 || token.len == 0 || gap.has_break && !token.looks_like_one() {
            continue;
        }
        out.push_str(&rest[..gap.len]);
        out.push_str(REDACTED);
        rest = &rest[gap.len + token.len..];
        // One too long for its line goes on in the next.
        while token.looks_like_one() {
            let gap = Gap::before(rest);
            token = Token::at(&rest[gap.len..]);
            if !gap.has_break || !token.looks_like_one() {
                break;
            }
            rest = &rest[gap.len + token.len..];
        }
    }
    out.push_str(rest);
    out
}

/// What is before a token, up to the last white space. An escape sequence right
/// before the token is not in it: it can have a piece of the token.
#[derive(Default)]
struct Gap {
    len: usize,
    has_break: bool,
}

impl Gap {
    fn before(text: &str) -> Self {
        let mut gap = Self::default();
        let mut at = 0;
        while let Some(c) = text[at..].chars().next() {
            if c.is_whitespace() {
                at += c.len_utf8();
                gap.len = at;
                gap.has_break |= is_line_break(c);
            } else {
                match escape_len(&text[at..]) {
                    0 => break,
                    len => at += len,
                }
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
    fn at(text: &str) -> Self {
        let mut token = Self { len: 0, shown: String::new() };
        let mut at = 0;
        while let Some(c) = text[at..].chars().next() {
            let escape = escape_len(&text[at..]);
            if escape > 0 {
                at += escape;
                continue;
            }
            if c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ')' | '}' | ';') {
                break;
            }
            at += c.len_utf8();
            token.len = at;
            token.shown.push(c);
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
        let ends = ["\x07", "\u{9c}", "\x1b\\"];
        let end = ends.iter().filter_map(|end| Some(rest.find(end)? + end.len())).min();
        // One that does not end is only what it starts with.
        return text.len() - rest.len() + end.unwrap_or(0);
    }
    if let Some(rest) = text.strip_prefix('\x1b') {
        let end = rest.trim_start_matches(|c| ('!'..='/').contains(&c));
        return text.len() - end.strip_prefix(|c: char| c.is_ascii_graphic()).unwrap_or(end).len();
    }
    text.chars().next().filter(|c| c.is_control() && !c.is_whitespace()).map_or(0, char::len_utf8)
}

fn find_ascii_case_insensitive(haystack: &str, needle_lower: &str) -> Option<usize> {
    let n = needle_lower.len();
    if n == 0 || haystack.len() < n {
        return None;
    }
    haystack.char_indices().find_map(|(idx, _)| {
        haystack
            .get(idx..idx + n)
            .is_some_and(|slice| slice.eq_ignore_ascii_case(needle_lower))
            .then_some(idx)
    })
}

#[cfg(test)]
mod tests {
    use tempest_core::browser::snapshot::strip_terminal_escapes;
    use tempest_core::issue::one_line;

    use super::*;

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
        ] {
            assert_eq!(redact_bearer_tokens(text), shown, "{text:?}");
        }
    }

    #[test]
    fn stripping_never_joins_a_secret_that_was_not_found() {
        const BITS: &[&str] = &[
            "\x1b", "[", "]", "(", "P", "\\", "\x07", "0", ";", "m", "B", "E", "7", "p", "a", "\r",
            "\n", " ", "\t", "\0", "\u{85}", "\u{9b}", "\u{9c}", "\u{9d}", "é",
        ];
        // The same numbers every time.
        let mut seed = 98_u64;
        let mut random = |below: usize| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 33) as usize % below
        };
        let mut joined = 0;
        for secret in ["ptk_demo1234", "pa55", "pa 5m"].into_iter().cycle().take(15_000) {
            let mut text = String::new();
            for c in secret.chars() {
                if random(3) == 0 {
                    (0..random(6)).for_each(|_| text.push_str(BITS[random(BITS.len())]));
                }
                match c {
                    ' ' => text.push_str([" ", "\n", "\r\n", "\x1bE", "\u{2028}"][random(5)]),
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
