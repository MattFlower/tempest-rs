//! Taking sign-ins and tokens out of what a program said, before it is shown to
//! people or given to agents.
//!
//! Only what is in an address is looked for (`https://user:password@host/`),
//! wherever it stands in the text. Another secret, as in `Authorization: Bearer …`
//! on a line of its own, is not found.

use std::net::Ipv6Addr;
use std::ops::Range;

/// Text paired with the original byte index in the input for each byte (`None`
/// for bytes of an inserted `…` placeholder), so callers can tell whether any
/// byte of a match in the raw text survived [`without_secrets`].
struct Tracked {
    text: String,
    origin: Vec<Option<usize>>,
}

impl Tracked {
    fn new(text: &str, offset: usize) -> Self {
        Self { text: text.to_owned(), origin: (offset..offset + text.len()).map(Some).collect() }
    }

    fn with_capacity(cap: usize) -> Self {
        Self { text: String::with_capacity(cap), origin: Vec::with_capacity(cap) }
    }

    fn push_slice(&mut self, from: &Self, range: Range<usize>) {
        self.text.push_str(&from.text[range.clone()]);
        self.origin.extend_from_slice(&from.origin[range]);
    }

    fn push_ellipsis(&mut self) {
        self.text.push('…');
        self.origin.extend(std::iter::repeat_n(None, '…'.len_utf8()));
    }
}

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
    let mut out = String::with_capacity(said.len());
    for line in said.split_inclusive('\n') {
        out.push_str(&without_secrets_line_tracked(Tracked::new(line, 0)).text);
    }
    out
}

fn without_secrets_line_tracked(tracked: Tracked) -> Tracked {
    let tracked = without_sign_in_and_at_secrets_tracked(tracked, false);
    hide_queries_and_tokens_tracked(tracked, false)
}

/// Result of [`without_secrets_in_output_with_surviving`]: the redacted output,
/// the per-byte surviving mask over the raw input, and (when any line needed
/// `\/` unescaping) the per-line unescaped text with its own surviving mask so
/// known-secret matchers see both literal backslashes and unescaped URLs.
pub(crate) struct RedactedOutput {
    pub clean: String,
    pub raw_surviving: Vec<bool>,
    pub unescaped: Option<(String, Vec<bool>)>,
}

/// [`without_secrets_in_output`], alongside surviving-byte masks for raw and
/// (when used) slash-unescaped lines.
pub(crate) fn without_secrets_in_output_with_surviving(said: &str) -> RedactedOutput {
    let mut clean = String::with_capacity(said.len());
    let mut raw_surviving = vec![false; said.len()];
    let mut unescaped_buf = String::with_capacity(said.len());
    let mut unescaped_surviving = Vec::with_capacity(said.len());
    let mut any_unescaped = false;
    let mut line_offset = 0;
    let left = |s: &str| (s.chars().filter(|c| *c != '…').count(), s.chars().count());
    for line in said.split_inclusive('\n') {
        let written = without_secrets_line_tracked(Tracked::new(line, line_offset));
        let plain = unescape_addresses_tracked(&written, true);
        let plain_text = plain.text.clone();
        let hidden = without_secrets_line_tracked(plain);
        let unescaped_raw = unescape_addresses_tracked(&Tracked::new(line, line_offset), true);
        let unescaped_text = unescaped_raw.text.clone();
        let read_first_raw = without_secrets_line_tracked(unescaped_raw);

        let use_read_first = left(&read_first_raw.text) < left(&hidden.text);
        let best_text = if use_read_first { &read_first_raw.text } else { &hidden.text };
        if best_text == &plain_text {
            clean.push_str(&written.text);
            let base_offset = unescaped_buf.len();
            unescaped_buf.push_str(line);
            unescaped_surviving.resize(base_offset + line.len(), false);
            for orig in written.origin.into_iter().flatten() {
                raw_surviving[orig] = true;
                unescaped_surviving[base_offset + (orig - line_offset)] = true;
            }
        } else {
            any_unescaped = true;
            let chosen_raw = if use_read_first { &read_first_raw } else { &hidden };
            clean.push_str(&chosen_raw.text);
            for orig in chosen_raw.origin.iter().copied().flatten() {
                raw_surviving[orig] = true;
            }
            let base_offset = unescaped_buf.len();
            if use_read_first || read_first_raw.text == hidden.text {
                let read_first_unesc =
                    without_secrets_line_tracked(Tracked::new(&unescaped_text, 0));
                unescaped_buf.push_str(&unescaped_text);
                unescaped_surviving.resize(base_offset + unescaped_text.len(), false);
                for orig in read_first_unesc.origin.into_iter().flatten() {
                    unescaped_surviving[base_offset + orig] = true;
                }
            } else {
                unescaped_buf.push_str(line);
                unescaped_surviving.resize(base_offset + line.len(), false);
                for orig in hidden.origin.iter().copied().flatten() {
                    unescaped_surviving[base_offset + (orig - line_offset)] = true;
                }
            }
        }
        line_offset += line.len();
    }
    let unescaped = any_unescaped.then_some((unescaped_buf, unescaped_surviving));
    RedactedOutput { clean, raw_surviving, unescaped }
}

/// [`without_secrets`], treating all of `path` as one path or name rather than
/// prose: addresses do not end at spaces, quotes, angle brackets, backticks or
/// line breaks.
fn without_secrets_whole(path: &str) -> String {
    let tracked = Tracked::new(path, 0);
    let tracked = without_sign_in_and_at_secrets_tracked(tracked, true);
    hide_queries_and_tokens_tracked(tracked, true).text
}

fn hide_queries_and_tokens_tracked(src: Tracked, whole: bool) -> Tracked {
    let mut dst = Tracked::with_capacity(src.text.len());
    let mut pos = 0;
    while let Some(start) = address_starts(&src.text[pos..]).next() {
        let after = pos + start.after;
        dst.push_slice(&src, pos..after);
        pos = after;
        if has_only_a_path(start.scheme) {
            continue;
        }
        let end = if whole { src.text.len() - pos } else { address_end(&src.text[pos..]) };
        push_without_query_and_tokens(&src, pos..pos + end, &mut dst);
        pos += end;
    }
    dst.push_slice(&src, pos..src.text.len());
    dst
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

/// Hide the sign-in of the first address on `line` up to its matching `@`
/// ([`sign_in_at`]), first replacing any secret after that `@` (in a query,
/// fragment or token-like path segment, or a query after an earlier `ssh://`)
/// that would otherwise pass for a machine's name once everything before `@`
/// is collapsed.
fn without_sign_in_and_at_secrets_tracked(src: Tracked, whole: bool) -> Tracked {
    let found = sign_in_at(&src.text, whole).map(|(first, at)| (first.after, at));
    let Some((first_after, at)) = found else {
        return src;
    };
    let after_start = at + 1;
    let (before, after) = (&src.text[..at], &src.text[after_start..]);
    let word =
        if whole { before } else { before.rsplit(char::is_whitespace).next().unwrap_or_default() };
    let end_of = |text: &str| if whole { text.len() } else { address_end(text) };
    let mut dst = Tracked::with_capacity(src.text.len());
    dst.push_slice(&src, 0..first_after);
    dst.push_ellipsis();
    dst.push_slice(&src, at..after_start);
    if let Some(address) = address_that_may_ask(word, whole) {
        let after_end = end_of(after);
        if address.contains(['?', '#']) {
            dst.push_ellipsis();
            dst.push_slice(&src, after_start + after_end..src.text.len());
            return dst;
        }
        let seg_end = after[..after_end].find(['/', '?', '#']).unwrap_or(after_end);
        let is_token = address
            .rsplit_once('/')
            .is_some_and(|(_, part)| looks_like_token(&format!("{part}@{}", &after[..seg_end])));
        if is_token {
            // If an earlier `ssh://` is on the line, collapsing across this
            // address's scheme would hide its scheme, so clean its rest now.
            dst.push_ellipsis();
            push_without_query_and_tokens(
                &src,
                after_start + seg_end..after_start + after_end,
                &mut dst,
            );
            dst.push_slice(&src, after_start + after_end..src.text.len());
            return dst;
        }
    }
    // Clean what follows `@` when `@` ends a sign-in: collapsing puts what
    // follows after the first scheme of the line, and if that is ssh, a query
    // here would pass for a path.
    match address_starts(before).filter(|start| !start.is_single_slash_path()).last() {
        Some(start) if !has_only_a_path(start.scheme) => {
            let after_end = end_of(after);
            push_without_query_and_tokens(&src, after_start..after_start + after_end, &mut dst);
            dst.push_slice(&src, after_start + after_end..src.text.len());
        }
        _ => dst.push_slice(&src, after_start..src.text.len()),
    }
    dst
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

/// Append `src.text[range]` (an address from after its `://`, `:/` or sign-in)
/// to `dst`, without its query and fragment and the parts of its path that look
/// like a token.
fn push_without_query_and_tokens(src: &Tracked, range: Range<usize>, dst: &mut Tracked) {
    let address = &src.text[range.clone()];
    let (path_len, asked_at) = match address.find(['?', '#']) {
        Some(at) => (at, Some(range.start + at)),
        None => (address.len(), None),
    };
    let path_end = range.start + path_len;
    let path = &src.text[range.start..path_end];
    let mut first = true;
    let mut seg_start = range.start;
    for part in path.split('/') {
        let seg_end = seg_start + part.len();
        if first {
            first = false;
            dst.push_slice(src, seg_start..seg_end);
        } else {
            dst.push_slice(src, seg_start - 1..seg_start);
            if looks_like_token(part) {
                dst.push_ellipsis();
            } else {
                dst.push_slice(src, seg_start..seg_end);
            }
        }
        seg_start = seg_end + 1;
    }
    if let Some(at) = asked_at {
        dst.push_slice(src, at..at + 1);
        dst.push_ellipsis();
    }
}

/// An address, from after its `://`, `:/` or sign-in, without its query and
/// fragment and the parts of its path that look like a token.
fn without_query_and_tokens(address: &str) -> String {
    let src = Tracked::new(address, 0);
    let mut dst = Tracked::with_capacity(address.len());
    push_without_query_and_tokens(&src, 0..address.len(), &mut dst);
    dst.text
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
    unescape_addresses_tracked(&Tracked::new(text, 0), stop_at_text_end).text
}

fn unescape_addresses_tracked(src: &Tracked, stop_at_text_end: bool) -> Tracked {
    let text = &src.text;
    let mut dst = Tracked::with_capacity(text.len());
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
        dst.push_slice(src, pushed..colon);
        let mut cur = colon;
        while cur < end {
            if text.as_bytes()[cur] == b'\\' {
                let mut slash = cur;
                while slash < end && text.as_bytes()[slash] == b'\\' {
                    slash += 1;
                }
                if slash < end && text.as_bytes()[slash] == b'/' {
                    dst.push_slice(src, slash..slash + 1);
                    cur = slash + 1;
                    continue;
                }
                dst.push_slice(src, cur..slash);
                cur = slash;
            } else {
                let next = text[cur..end].find('\\').map_or(end, |i| cur + i);
                dst.push_slice(src, cur..next);
                cur = next;
            }
        }
        pushed = end;
        scan = end;
    }
    dst.push_slice(src, pushed..text.len());
    dst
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
/// last `@` on its line that can end a sign-in ([`sign_in_at`]). That can be
/// more than a sign-in, because a password typed in unescaped can have
/// anything in it, spaces too; an `@` that starts a word (such as a scoped
/// package name `@team/tool`) is skipped unless an earlier address on the line
/// looks like an unclosed sign-in.
#[cfg(test)]
pub(crate) fn without_sign_ins(said: &str) -> String {
    said.split_inclusive('\n').map(without_sign_ins_in_line).collect()
}

#[cfg(test)]
fn without_sign_ins_in_line(line: &str) -> String {
    match sign_in_at(line, false) {
        Some((start, at)) => format!("{}…{}", &line[..start.after], &line[at..]),
        None => line.to_owned(),
    }
}

/// The first address start and the last `@` on `line` that can end a sign-in.
///
/// In a standalone path (`whole`), any `@` after the first address counts.
/// In prose, an `@` that starts a word (like ` @team/tool`, ` '@team/tool'`,
/// or ` @team/tool@1.2.3`) does not, unless an earlier address on the line looks
/// like an unclosed sign-in (such as `https://user:pass `) with no `@` before
/// it to close it.
fn sign_in_at(line: &str, whole: bool) -> Option<(AddressStart<'_>, usize)> {
    let first = address_starts(line).next()?;
    if whole {
        let at = line.rfind('@').filter(|&at| first.after <= at)?;
        return Some((first, at));
    }
    let at = line
        .rmatch_indices('@')
        .map(|(at, _)| at)
        .take_while(|&at| first.after <= at)
        .find(|&at| !is_word_at(line, at) || has_unclosed_sign_in(line, at))?;
    Some((first, at))
}

/// Whether the `@` at `at` in `line` starts a whitespace-delimited word (with
/// optional opening quotes, brackets, or ANSI SGR color codes, like
/// ` @team/tool`, ` '@team/tool'`, or ` \x1b[36m@team/tool`), or is a later `@`
/// inside such a word (like ` @team/tool@1.2.3`) with no address starting
/// inside that word.
fn is_word_at(line: &str, at: usize) -> bool {
    let before = &line[..at];
    let word = before.rsplit(char::is_whitespace).next().unwrap_or_default();
    let word = strip_word_prefixes(word);
    word.is_empty() || (word.starts_with('@') && address_starts(word).next().is_none())
}

/// Strip leading opening delimiters and ANSI SGR color sequences (`\x1b[...m`)
/// from `text`.
fn strip_word_prefixes(mut text: &str) -> &str {
    loop {
        let next = text.trim_start_matches(['\'', '"', '(', '[', '{', '`', '<']);
        if let Some(after_sgr) = strip_leading_sgr(next) {
            text = after_sgr;
        } else {
            return next;
        }
    }
}

/// Strip one leading ANSI SGR sequence (`\x1b[0-9;]*m`) from `text`.
fn strip_leading_sgr(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("\x1b[")?;
    let end = rest.bytes().position(|b| !(b.is_ascii_digit() || b == b';'))?;
    (rest.as_bytes()[end] == b'm').then(|| &rest[end + 1..])
}

/// Whether `text` contains anything besides whitespace, opening delimiters, and
/// ANSI SGR color sequences.
fn has_non_delimiter_text(mut text: &str) -> bool {
    loop {
        text = text.trim_start_matches(|c: char| c.is_whitespace() || "'\"([<{`".contains(c));
        if let Some(after_sgr) = strip_leading_sgr(text) {
            text = after_sgr;
            continue;
        }
        return !text.is_empty();
    }
}

/// Whether any address starting before `at` looks like an unclosed sign-in
/// (for instance `https://user:pass `, `https://deploy:8080 `, a bare token
/// ending in a space, or a password containing `@` and ending in a space) with
/// no earlier `@` before `at` followed by a recognizable host and intervening
/// words to close it.
fn has_unclosed_sign_in(line: &str, at: usize) -> bool {
    let before = &line[..at];
    address_starts(before).any(|start| {
        let tail = &before[start.after..];
        let closed = is_closed_address(start.scheme, tail)
            || tail
                .match_indices('@')
                .any(|(i, _)| is_closed_address(start.scheme, &tail[i + 1..]));
        !closed
    })
}

/// Whether `text` starts with a recognizable host (or `file:///`) followed by
/// at least one non-delimiter word before the end of `text`.
fn is_closed_address(scheme: &str, text: &str) -> bool {
    let token = text.split(char::is_whitespace).next().unwrap_or_default();
    let between = &text[token.len()..];
    has_non_delimiter_text(between) && starts_with_valid_host(scheme, token)
}

/// Whether `token` (the first non-whitespace run right after `scheme://` or
/// `scheme:/`) begins with a recognizable host (and optional port) before its
/// path, query, fragment or end.
fn starts_with_valid_host(scheme: &str, token: &str) -> bool {
    if scheme.eq_ignore_ascii_case("file") && token.starts_with('/') {
        return true;
    }
    let mut end = token.find(['/', '?', '#']).unwrap_or(token.len());
    for (i, c) in token[..end].char_indices() {
        let rest = &token[i + c.len_utf8()..end];
        let closes_address = match c {
            '\'' | '"' | '`' | '>' => !rest.starts_with(char::is_alphanumeric),
            '<' => rest.starts_with('/'),
            '\x1b' => strip_leading_sgr(&token[i..end])
                .is_some_and(|after| !after.starts_with(char::is_alphanumeric)),
            _ => false,
        };
        if closes_address {
            end = i;
            break;
        }
    }
    let mut authority = &token[..end];
    while let Some(last) = authority.chars().next_back() {
        let strip = matches!(last, ',' | ';' | ')' | '}')
            || (last == ']' && !authority.starts_with('['))
            || (last == '.' && !authority.ends_with(".."));
        if !strip {
            break;
        }
        authority = &authority[..authority.len() - last.len_utf8()];
    }
    authority == "…" || is_valid_host_port(authority)
}

/// Whether `authority` is a recognizable `host` or `host:port` (bracketed IPv6,
/// `localhost`, or a dotted hostname/IPv4 without token-like labels) rather
/// than a `user:password` or bare token.
fn is_valid_host_port(authority: &str) -> bool {
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((ip, after)) = rest.split_once(']') else {
            return false;
        };
        if ip.parse::<Ipv6Addr>().is_err() {
            return false;
        }
        return match after.strip_prefix(':') {
            Some(port) => is_valid_port(port),
            None => after.is_empty(),
        };
    }
    let host = match authority.split_once(':') {
        Some((host, port)) if is_valid_port(port) => host,
        Some(_) => return false,
        None => authority,
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let host = host.strip_suffix('.').unwrap_or(host);
    host.contains('.')
        && host.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && !looks_like_token(label)
                && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn is_valid_port(port: &str) -> bool {
    !port.is_empty()
        && !port.starts_with('0')
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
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

/// Text with its `%XX` escapes turned back into the raw bytes they stand for.
/// A `%` that begins no escape is kept as-is.
pub(crate) fn percent_decode_bytes(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escaped = (bytes[at] == b'%')
            .then(|| text.get(at + 1..at + 3))
            .flatten()
            .filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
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
    out
}

/// Text with its `%XX` escapes turned back into the bytes they stand
/// for. A `%` that begins no escape is kept.
pub fn percent_decode(text: &str) -> String {
    String::from_utf8_lossy(&percent_decode_bytes(text)).into_owned()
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
