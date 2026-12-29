//! Taking sign-ins and tokens out of what a program said, before it is shown to
//! people or given to agents.
//!
//! Only what is in an address is looked for (`https://user:password@host/`),
//! wherever it stands in the text. Another secret, as in `Authorization: Bearer …`
//! on a line of its own, is not found.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;

/// What a machine said, to be shown: with `…` for the sign-in of any address
/// in it ([`without_sign_ins`]), for its query and fragment, and for each part
/// of its path that looks like a token. The last part too, unlike in
/// `host_worktrees::shown_address`: where an address in a message ends is a guess, and a
/// name hidden there costs little. Over ssh, and in a `file:` address, the
/// path is a path, and all after the sign-in is kept — except any address
/// nested inside it. Known schemes are also matched with a single slash
/// (`https:/…`), which POSIX path normalisation collapses `://` into.
///
/// To be given what was said as it was: once [`without_sign_ins`] has been
/// over it, a query with an `@` in it cannot be told from a machine's name.
pub fn without_secrets(said: &str) -> String {
    let said: String =
        said.split_inclusive('\n').map(|line| without_secrets_at_sign(line, false)).collect();
    let said = without_sign_ins(&said);
    hide_queries_and_tokens(&said, false)
}

/// [`without_secrets`], treating all of `path` as one path or name rather than
/// prose: addresses do not end at spaces, quotes, angle brackets, backticks or
/// line breaks.
fn without_secrets_whole(path: &str) -> String {
    let said = without_secrets_at_sign(path, true);
    let said = without_sign_ins_in_line(&said);
    hide_queries_and_tokens(&said, true)
}

fn hide_queries_and_tokens(said: &str, whole: bool) -> String {
    let mut shown = String::with_capacity(said.len());
    let mut left = said;
    while let Some(start) = address_starts(left).next() {
        let (before, after) = left.split_at(start.after);
        shown.push_str(before);
        left = after;
        if has_only_a_path(start.scheme) {
            continue;
        }
        let end = if whole { after.len() } else { address_end(after) };
        let (address, rest) = after.split_at(end);
        left = rest;
        shown.push_str(&without_query_and_tokens(address));
    }
    shown + left
}

/// Where an address starts in `text`: `scheme` is its scheme, `colon` is the
/// index of `:`, and `after` is the index right after `://`, or after `:/` for
/// a known scheme (as POSIX path normalisation leaves one).
#[derive(Clone, Copy)]
struct AddressStart<'a> {
    scheme: &'a str,
    colon: usize,
    after: usize,
    double_slash: bool,
}

impl AddressStart<'_> {
    /// Whether this start is a single-slash path-only scheme (`ssh:/`,
    /// `git+ssh:/`, `ssh+git:/`). Those still trigger sign-in redaction, but
    /// must not override an outer non-path address (`https://…/ssh:/…`) when
    /// deciding whether an `@` or query belongs to it.
    fn is_single_slash_path(self) -> bool {
        !self.double_slash && has_only_a_path(self.scheme)
    }
}

/// Each `scheme://` (or known `scheme:/`) start in `text`, in order.
fn address_starts(text: &str) -> impl Iterator<Item = AddressStart<'_>> {
    text.match_indices(':').filter_map(|(colon, _)| {
        let rest = &text[colon + 1..];
        let scheme = scheme_at_end(&text[..colon]);
        if rest.starts_with("//") {
            Some(AddressStart { scheme, colon, after: colon + "://".len(), double_slash: true })
        } else if rest.starts_with('/') && is_single_slash_scheme(scheme) {
            Some(AddressStart { scheme, colon, after: colon + ":/".len(), double_slash: false })
        } else {
            None
        }
    })
}

/// Schemes recognized even with a single slash (`https:/`), as POSIX path
/// normalisation collapses `://` into `:/`. Arbitrary words before `:/` are not
/// matched, so drive letters (`C:/`), `PATH` entries and `host:/path` stay
/// untouched.
pub(crate) fn is_single_slash_scheme(scheme: &str) -> bool {
    const SCHEMES: &[&str] = &[
        "http",
        "https",
        "ssh",
        "git",
        "git+ssh",
        "ssh+git",
        "git+http",
        "git+https",
        "ftp",
        "ftps",
        "sftp",
        "ws",
        "wss",
    ];
    SCHEMES.iter().any(|known| scheme.eq_ignore_ascii_case(known))
}

/// The scheme of an address, given the text up to its `://` or `:/`.
fn scheme_at_end(before: &str) -> &str {
    let is_in_scheme = |c: char| c.is_ascii_alphanumeric() || "+.-".contains(c);
    before.rsplit(|c| !is_in_scheme(c)).next().unwrap_or_default()
}

/// Whether all after the sign-in of an address with this scheme is a path,
/// a `?` in it too.
pub(crate) fn has_only_a_path(scheme: &str) -> bool {
    is_over_ssh(scheme) || scheme.eq_ignore_ascii_case("file")
}

/// Whether no address has this in it, wherever it is written.
fn ends_address(c: char) -> bool {
    c.is_whitespace() || "\"<>`".contains(c)
}

/// Where an address ends that `text` starts in the middle of: at the first
/// space, or mark that none has in it. Git puts an address it names between
/// apostrophes, but one can have an apostrophe of its own, as in `/o'brien/`.
/// So the last one ends it, and only if no letter or digit follows it.
fn address_end(text: &str) -> usize {
    let end = text.find(ends_address).unwrap_or(text.len());
    match text[..end].rfind('\'') {
        Some(quote) if !text[quote..end].contains(char::is_alphanumeric) => quote,
        _ => end,
    }
}

/// A line with `…` for what follows its last `@`, where that is in an address
/// but does not end its sign-in: in its query or fragment, or in a part of its
/// path that looks like a token. [`without_sign_ins`] leaves out all before that
/// `@`, and what follows would then pass for the name of a machine.
fn without_secrets_at_sign(line: &str, whole: bool) -> Cow<'_, str> {
    let Some((before, after)) = line.rsplit_once('@') else {
        return Cow::Borrowed(line);
    };
    let word =
        if whole { before } else { before.rsplit(char::is_whitespace).next().unwrap_or_default() };
    let end_of = |text: &str| if whole { text.len() } else { address_end(text) };
    if let Some(address) = address_that_may_ask(word, whole) {
        let after_end = end_of(after);
        if address.contains(['?', '#']) {
            return Cow::Owned(format!("{before}@…{}", &after[after_end..]));
        }
        let seg_end = after[..after_end].find(['/', '?', '#']).unwrap_or(after_end);
        let is_token = address
            .rsplit_once('/')
            .is_some_and(|(_, part)| looks_like_token(&format!("{part}@{}", &after[..seg_end])));
        if is_token {
            // If an earlier `ssh://` is on the line, [`without_sign_ins`] will
            // collapse across this address's scheme, so clean its rest now.
            let tail = without_query_and_tokens(&after[seg_end..after_end]);
            return Cow::Owned(format!("{before}@…{tail}{}", &after[after_end..]));
        }
    }
    // It ends a sign-in. [`without_sign_ins`] puts what follows after the first
    // scheme of the line, and if that is ssh, its query would pass for a path.
    match address_starts(before).filter(|start| !start.is_single_slash_path()).last() {
        Some(start) if !has_only_a_path(start.scheme) => {
            let (address, rest) = after.split_at(end_of(after));
            Cow::Owned(format!("{before}@{}{rest}", without_query_and_tokens(address)))
        }
        _ => Cow::Borrowed(line),
    }
}

/// The first address in `word`, from after its `://` or `:/`. If that is only a
/// path, the one with a query that has not ended, as all that follows is in
/// that, or else the last; none if that is only a path as well.
fn address_that_may_ask<'a>(word: &'a str, whole: bool) -> Option<&'a str> {
    let starts = |text: &'a str| address_starts(text).filter(|start| !start.is_single_slash_path());
    let more_than_a_path =
        |start: AddressStart<'_>| (!has_only_a_path(start.scheme)).then(|| &word[start.after..]);
    let with_open_query = |start: AddressStart<'_>| {
        let address = more_than_a_path(start)?;
        // A `?` after the next address start is not known to be this one's.
        let next = starts(address).next().map_or(address.len(), |next| next.colon);
        let own = &address[..next];
        // In JSON, the quote it began with ends it. One in its query is escaped,
        // or has more of that after it. In XML, a closing tag does, if no other
        // comes before it: that is in its query. A standalone path has neither.
        let before = word[..start.colon].strip_suffix(start.scheme)?;
        let is_last_quote = |(own, rest): (&str, &str)| {
            !own.ends_with('\\') && rest.starts_with([',', ':', '}', ']'])
        };
        let has_ended = !whole
            && (before.ends_with('"') && address.split_once('"').is_some_and(is_last_quote)
                || before.ends_with('>')
                    && address.split_once('<').is_some_and(|(_, tag)| tag.starts_with('/')));
        (own.contains(['?', '#']) && !has_ended).then_some(address)
    };
    more_than_a_path(starts(word).next()?)
        .or_else(|| starts(word).find_map(with_open_query))
        .or_else(|| more_than_a_path(starts(word).last()?))
}

/// An address, from after its `://`, `:/` or sign-in, without its query and
/// fragment and the parts of its path that look like a token.
fn without_query_and_tokens(address: &str) -> String {
    let (address, asked) = match address.find(['?', '#']) {
        Some(at) if address[at..].starts_with('#') => (&address[..at], "#…"),
        Some(at) => (&address[..at], "?…"),
        None => (address, ""),
    };
    let mut parts = address.split('/');
    let mut shown = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        shown.push('/');
        shown.push_str(if looks_like_token(part) { "…" } else { part });
    }
    shown + asked
}

/// Where the `://` (or known `scheme:/`) at `colon` ends, its slashes escaped
/// with `\` or not.
fn escaped_address_after(text: &str, colon: usize) -> Option<usize> {
    let after_one = text[colon + 1..].trim_start_matches('\\').strip_prefix('/')?;
    if let Some(after_two) = after_one.trim_start_matches('\\').strip_prefix('/') {
        return Some(text.len() - after_two.len());
    }
    is_single_slash_scheme(scheme_at_end(&text[..colon])).then_some(text.len() - after_one.len())
}

/// Where the `://` (or known `scheme:/`) of the first address in `text` ends,
/// its slashes escaped with `\` or not.
pub fn first_address_prefix_end(text: &str) -> Option<usize> {
    text.match_indices(':').find_map(|(colon, _)| escaped_address_after(text, colon))
}

/// `text` with `\\+/` unescaped to `/` inside each address (`://` or known
/// `scheme:/`, slashes escaped or not). When `stop_at_text_end` is true, each
/// address ends where one in prose does; otherwise it runs to the end of
/// `text`, for a standalone path.
fn unescape_addresses(text: &str, stop_at_text_end: bool) -> String {
    static SLASH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\\+/").expect("a valid pattern"));
    let mut out = String::with_capacity(text.len());
    let mut pushed = 0;
    let mut scan = 0;
    while let Some(rel) = text[scan..].find(':') {
        let colon = scan + rel;
        if escaped_address_after(text, colon).is_none() {
            scan = colon + 1;
            continue;
        }
        let end = if stop_at_text_end {
            colon + text[colon..].find(ends_address).unwrap_or(text.len() - colon)
        } else {
            text.len()
        };
        out.push_str(&text[pushed..colon]);
        out.push_str(&SLASH.replace_all(&text[colon..end], "/"));
        pushed = end;
        scan = end;
    }
    out.push_str(&text[pushed..]);
    out
}

/// Apply `hide` to `text` as written and after unescaping `\\+/` inside
/// addresses, picking whichever hides more while leaving text with nothing to
/// hide as it was written.
fn hide_with_unescaped(
    text: &str,
    stop_at_text_end: bool,
    hide: impl Fn(&str) -> String,
) -> String {
    // What is found depends on which address is the first of the line, and
    // read, that can be another. So both are tried, and what hides more is shown.
    let written = hide(text);
    let plain = unescape_addresses(&written, stop_at_text_end);
    let (hidden, read_first) = (hide(&plain), hide(&unescape_addresses(text, stop_at_text_end)));
    let left = |s: &str| (s.chars().filter(|c| *c != '…').count(), s.chars().count());
    let hidden = if left(&read_first) < left(&hidden) { read_first } else { hidden };
    if hidden == plain { written } else { hidden }
}

/// The address of a page, and nothing else, without its sign-in, its query and
/// fragment, and the parts of its path that look like a token. Where its sign-in
/// can be is known, so an `@` further on stays: `/package/@types/node`. Another
/// address in its path (`web.archive.org/web/…/https://…`) loses its own too.
pub fn page_without_secrets(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return without_secrets_in_output(url);
    };
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    let (address, asked) = rest.split_at(end);
    let mut address = address.to_owned();
    // As a browser reads it: `\` is `/`, and more of them than two say nothing.
    if ["http", "https"].iter().any(|web| scheme.eq_ignore_ascii_case(web)) {
        address = address.replace('\\', "/").trim_start_matches('/').to_owned();
    }
    let mut parts = Vec::new();
    // Whether a sign-in can be next: of this address, or of one within.
    let mut is_start = true;
    for (at, part) in address.split('/').enumerate() {
        let read = percent_decode(part);
        parts.push(match part.rsplit_once('@') {
            _ if at > 0 && looks_like_token(part) => "…",
            Some((_, host)) if is_start => host,
            _ if read.contains('@') && (is_start || read.contains("://")) => "…",
            _ => part,
        });
        // One slash can have been lost of an address within: `https:/name`.
        is_start = part.ends_with(':') || part.is_empty() && is_start && at > 0;
    }
    format!("{scheme}://{}", without_query_and_tokens(&(parts.join("/") + asked)))
}

/// [`without_secrets`], for what a script printed, or a name that can be
/// anything: also of an address written with `https:\/\/` (or `https:\/`), as
/// JSON may have it, which that would not know for one.
/// One with nothing to hide stays as it was written.
pub fn without_secrets_in_output(said: &str) -> String {
    said.split_inclusive('\n')
        .map(|line| hide_with_unescaped(line, true, without_secrets))
        .collect()
}

/// [`without_secrets`], for a standalone path or name that can be anything:
/// addresses in it do not end at spaces, quotes, angle brackets, backticks or
/// line breaks, and slashes escaped with `\` are read as `/` where that hides
/// more. One with nothing to hide stays as it was written.
pub fn without_secrets_in_path(path: &str) -> String {
    hide_with_unescaped(path, false, without_secrets_whole)
}

/// What git said, with `…` for all between the start of an address and the
/// last `@` of its line. That can be more than a sign-in, but a password
/// someone typed in unescaped can have anything in it, spaces too.
pub(crate) fn without_sign_ins(said: &str) -> String {
    said.split_inclusive('\n').map(without_sign_ins_in_line).collect()
}

fn without_sign_ins_in_line(line: &str) -> String {
    match (address_starts(line).next(), line.rfind('@')) {
        (Some(start), Some(at)) if start.after <= at => {
            format!("{}…{}", &line[..start.after], &line[at..])
        }
        _ => line.to_owned(),
    }
}

pub(crate) fn is_over_ssh(scheme: &str) -> bool {
    ["ssh", "git+ssh", "ssh+git"].iter().any(|ssh| scheme.eq_ignore_ascii_case(ssh))
}

/// The runs of 8 or more letters and digits in `text` that have both.
pub(crate) fn mixed_runs(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_ascii_alphanumeric()).filter(|run| {
        run.len() >= 8
            && run.contains(|c: char| c.is_ascii_digit())
            && run.contains(|c: char| c.is_ascii_alphabetic())
    })
}

/// Whether a part of an address's path looks like a token: 16 characters or
/// more, with letters and digits mixed, however they are written.
pub(crate) fn looks_like_token(part: &str) -> bool {
    part.len() >= 16 && mixed_runs(&percent_decode(part)).next().is_some()
}

/// Text with its `%XX` escapes turned back into the bytes they stand
/// for. A `%` that begins no escape is kept.
pub fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escaped = (bytes[at] == b'%')
            .then(|| text.get(at + 1..at + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(byte) => {
                out.push(byte);
                at += 3;
            }
            None => {
                out.push(bytes[at]);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pages_address_is_shown_without_what_gives_access() {
        for (url, shown) in [
            ("https://u:pw@x.test/a?k=demo#top", "https://x.test/a?…"),
            ("https://u:p@w@x.test", "https://x.test"),
            ("https://x.test?next=a@b.c", "https://x.test?…"),
            ("https://x.test/a#key=demo", "https://x.test/a#…"),
            ("https://hooks.test/T0/a1b2c3d4e5f6a7b8c9d0", "https://hooks.test/T0/…"),
            ("https://npm.test/package/@types/node", "https://npm.test/package/@types/node"),
            ("http://localhost:5173/", "http://localhost:5173/"),
            ("not a url", "not a url"),
            ("app:///a1b2c3d4e5f6a7b8", "app:///…"),
            ("https://x.test/invite:access@abc12345", "https://x.test/…"),
            ("https://wiki.test/wiki/User:al@x.test", "https://wiki.test/wiki/User:al@x.test"),
            ("https:///sam:pw@x.test/a", "https://x.test/a"),
            (r"https://x.test\a1b2c3d4e5f6a7b8c9d0", "https://x.test/…"),
            (r"https://sam:pw@x.test\a", "https://x.test/a"),
            (
                "https://web.test/2020/https://sam:pw@x.test/a",
                "https://web.test/2020/https://x.test/a",
            ),
            ("https://web.test/https:/token@x.test/a", "https://web.test/https:/x.test/a"),
            ("https://web.test/https%3A%2F%2Fsam%3Apw%40x.test", "https://web.test/…"),
        ] {
            assert_eq!(page_without_secrets(url), shown, "{url}");
        }
    }
}
