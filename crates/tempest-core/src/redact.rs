//! Taking sign-ins and tokens out of what a program said, before it is shown to
//! people or given to agents.
//!
//! Only what is in an address is looked for (`https://user:password@host/`),
//! wherever it stands in the text. Another secret, as in `Authorization: Bearer …`
//! on a line of its own, is not found.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::{Captures, Regex};

/// What a machine said, to be shown: with `…` for the sign-in of any address
/// in it ([`without_sign_ins`]), for its query and fragment, and for each part
/// of its path that looks like a token. The last part too, unlike in
/// `host_worktrees::shown_address`: where an address in a message ends is a guess, and a
/// name hidden there costs little. Over ssh, and in a `file:` address, the
/// path is a path, and all after the sign-in is kept.
///
/// To be given what was said as it was: once [`without_sign_ins`] has been
/// over it, a query with an `@` in it cannot be told from a machine's name.
pub fn without_secrets(said: &str) -> String {
    let said: String = said.split_inclusive('\n').map(without_secrets_at_sign).collect();
    let said = without_sign_ins(&said);
    let mut shown = String::with_capacity(said.len());
    let mut left = said.as_str();
    while let Some(at) = left.find("://") {
        let (before, after) = left.split_at(at + "://".len());
        shown.push_str(before);
        left = after;
        if has_only_a_path(scheme_at_end(&before[..at])) {
            continue;
        }
        let (address, rest) = after.split_at(address_end(after));
        left = rest;
        shown.push_str(&without_query_and_tokens(address));
    }
    shown + left
}

/// The scheme of an address, given the text up to its `://`.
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
fn without_secrets_at_sign(line: &str) -> Cow<'_, str> {
    let Some((before, after)) = line.rsplit_once('@') else {
        return Cow::Borrowed(line);
    };
    let word = before.rsplit(char::is_whitespace).next().unwrap_or_default();
    if let Some(address) = address_that_may_ask(word) {
        let mut end = address_end(after);
        let mut is_secret = address.contains(['?', '#']);
        if !is_secret {
            end = after[..end].find(['/', '?', '#']).unwrap_or(end);
            is_secret = address
                .rsplit_once('/')
                .is_some_and(|(_, part)| looks_like_token(&format!("{part}@{}", &after[..end])));
        }
        if is_secret {
            return Cow::Owned(format!("{before}@…{}", &after[end..]));
        }
    }
    // It ends a sign-in. [`without_sign_ins`] puts what follows after the first
    // scheme of the line, and if that is ssh, its query would pass for a path.
    match before.rfind("://") {
        Some(at) if !has_only_a_path(scheme_at_end(&before[..at])) => {
            let (address, rest) = after.split_at(address_end(after));
            Cow::Owned(format!("{before}@{}{rest}", without_query_and_tokens(address)))
        }
        _ => Cow::Borrowed(line),
    }
}

/// The first address in `word`, from after its `://`. If that is only a path, the
/// one with a query that has not ended, as all that follows is in that, or else
/// the last; none if that is only a path as well.
fn address_that_may_ask(word: &str) -> Option<&str> {
    let more_than_a_path = |at: usize| {
        let scheme = scheme_at_end(&word[..at]);
        (!has_only_a_path(scheme)).then(|| &word[at + "://".len()..])
    };
    let with_open_query = |at: usize| {
        let address = more_than_a_path(at)?;
        // A `?` after the next `://` is not known to be this one's.
        let own = address.split("://").next().unwrap_or_default();
        // In JSON, the quote it began with ends it. One in its query is escaped,
        // or has more of that after it. In XML, a closing tag does, if no other
        // comes before it: that is in its query.
        let before = word[..at].strip_suffix(scheme_at_end(&word[..at]))?;
        let is_last_quote = |(own, rest): (&str, &str)| {
            !own.ends_with('\\') && rest.starts_with([',', ':', '}', ']'])
        };
        let has_ended = before.ends_with('"') && address.split_once('"').is_some_and(is_last_quote)
            || before.ends_with('>')
                && address.split_once('<').is_some_and(|(_, tag)| tag.starts_with('/'));
        (own.contains(['?', '#']) && !has_ended).then_some(address)
    };
    more_than_a_path(word.find("://")?)
        .or_else(|| word.match_indices("://").find_map(|(at, _)| with_open_query(at)))
        .or_else(|| more_than_a_path(word.rfind("://")?))
}

/// An address, from after its `://` or its sign-in, without its query and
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

/// [`without_secrets`], for what a script printed, or a name that can be
/// anything: also of an address written with `https:\/\/`, as JSON may have it,
/// which that would not know for one.
/// One with nothing to hide stays as it was written.
pub fn without_secrets_in_output(said: &str) -> String {
    static ADDRESS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#":\\*/\\*/[^\s"<>`]*"#).expect("a valid pattern"));
    static SLASH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\\+/").expect("a valid pattern"));
    let read = |line: &str| {
        let plain = |address: &Captures<'_>| SLASH.replace_all(&address[0], "/").into_owned();
        ADDRESS.replace_all(line, plain).into_owned()
    };
    // What is found depends on which address is the first of the line, and
    // read, that can be another. So both are tried, and what hides more is shown.
    let shown = |line: &str| {
        let written = without_secrets(line);
        let plain = read(&written);
        let (hidden, read_first) = (without_secrets(&plain), without_secrets(&read(line)));
        let left = |text: &str| (text.chars().filter(|c| *c != '…').count(), text.chars().count());
        let hidden = if left(&read_first) < left(&hidden) { read_first } else { hidden };
        if hidden == plain { written } else { hidden }
    };
    said.split_inclusive('\n').map(shown).collect()
}

/// What git said, with `…` for all between the start of an address and the
/// last `@` of its line. That can be more than a sign-in, but a password
/// someone typed in unescaped can have anything in it, spaces too.
pub(crate) fn without_sign_ins(said: &str) -> String {
    let shown = |line: &str| match (line.find("://"), line.rfind('@')) {
        (Some(scheme), Some(at)) if scheme < at => {
            format!("{}://…{}", &line[..scheme], &line[at..])
        }
        _ => line.to_owned(),
    };
    said.split_inclusive('\n').map(shown).collect()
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
