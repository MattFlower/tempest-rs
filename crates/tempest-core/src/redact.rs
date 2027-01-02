//! Taking sign-ins, tokens, auth headers, private keys and secret assignments
//! out of what a program said, before it is shown to people or given to agents.
//!
//! Covers both secrets inside addresses (`https://user:password@host/`,
//! queries, fragments and token-like path segments) and non-address secrets
//! printed by scripts or tools (HTTP `Authorization` / `Cookie` / secret
//! headers, `Bearer` tokens, `NAME_TOKEN=value` / JSON secret fields,
//! well-known provider token prefixes, JWTs, and PEM private key blocks).

use std::borrow::Cow;
use std::collections::HashMap;
use std::net::Ipv6Addr;
use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

pub use known::{
    REDACTED, redact, redact_folded, redact_prompt, redact_sent_in_form, redact_with_bearer_tokens,
};

/// Put every string in `value`, however deep, through `redact`.
pub fn redact_json_strings(value: &mut Value, redact: &dyn Fn(&str) -> String) {
    match value {
        Value::String(s) => *s = redact(s),
        Value::Array(items) => {
            for item in items {
                redact_json_strings(item, redact);
            }
        }
        Value::Object(map) => {
            for v in map.values_mut() {
                redact_json_strings(v, redact);
            }
        }
        _ => {}
    }
}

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

    fn slice(&self, range: Range<usize>) -> Self {
        Self { text: self.text[range.clone()].to_owned(), origin: self.origin[range].to_vec() }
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

/// What a machine or program said, to be shown: with `…` for the sign-in of
/// any address in it ([`without_sign_ins`]), for its query and fragment, for
/// each part of its path that looks like a token, and for non-address secrets
/// (auth headers, `Bearer` tokens, secret key-value assignments, well-known
/// token prefixes, JWTs, and PEM private keys). The last path segment too,
/// unlike in `host_worktrees::shown_address`: where an address in a message
/// ends is a guess, and a name hidden there costs little. Over ssh, and in a
/// `file:` address, the path is a path, and all after the sign-in is kept —
/// except any address nested inside it. Known schemes are also matched with a
/// single slash (`https:/…`), which POSIX path normalisation collapses `://`
/// into.
///
/// To be given what was said as it was: once [`without_sign_ins`] has been
/// over it, a query with an `@` in it cannot be told from a machine's name.
pub fn without_secrets(said: &str) -> String {
    without_secrets_with_surviving(said).0
}

fn without_secrets_line_tracked(tracked: Tracked) -> Tracked {
    let tracked = without_sign_in_and_at_secrets_tracked(tracked, false);
    hide_queries_and_tokens_tracked(tracked, false)
}

/// [`without_secrets`], alongside a per-byte mask over `said` marking which
/// original bytes survived into the returned string (i.e. were not replaced by
/// `…`).
pub(crate) fn without_secrets_with_surviving(said: &str) -> (String, Vec<bool>) {
    let tracked = Tracked::new(said, 0);
    let (tracked, extra) = redact_non_address_secrets_tracked(tracked, true, &[]);
    let tracked = without_address_secrets_tracked(tracked);
    let tracked = redact_json_escaped_addresses_tracked(tracked, false);
    let (tracked, _) = redact_non_address_secrets_tracked(tracked, false, &extra);
    let mut surviving = vec![false; said.len()];
    for orig in tracked.origin.into_iter().flatten() {
        surviving[orig] = true;
    }
    (tracked.text, surviving)
}

/// Find address sign-ins split across line breaks (such as
/// `https://build:pass\n@forge.test/app.git` or
/// `https://build:line1\nline2@forge.test/app.git`), returning sorted
/// non-overlapping `(prefix_end, at_abs)` byte ranges covering each wrapped
/// userinfo span from right after `scheme://` up to the `@` before the host.
fn find_multiline_sign_ins(text: &str) -> Vec<(usize, usize)> {
    if !text.contains('\n') {
        return Vec::new();
    }
    let mut lines: Vec<(usize, usize)> = Vec::new();
    let mut pos = 0;
    for line in text.split_inclusive('\n') {
        lines.push((pos, pos + line.len()));
        pos += line.len();
    }

    fn last_address_on(body: &str) -> Option<(&str, usize)> {
        let mut last = address_starts(body).last().map(|s| (s.scheme, s.after));
        if body.contains('\\') {
            let mut scan = 0;
            while let Some((colon, after)) = find_next_escaped_address(body, scan) {
                let scheme = scheme_at_end(&body[..colon]);
                if last.is_none_or(|(_, prev_after)| after > prev_after) {
                    last = Some((scheme, after));
                }
                scan = after;
            }
        }
        last
    }

    let mut spans = Vec::new();
    let mut i = 0;
    let mut cur_start = lines[0].0;
    while i < lines.len() {
        let line_end = lines[i].1;
        let line = &text[cur_start..line_end];
        let body = line.trim_end_matches(['\r', '\n']);

        let mut merged: Option<(usize, usize, usize)> = None;
        if line.ends_with('\n')
            && let Some((scheme, after)) = last_address_on(body)
        {
            let tail = &body[after..];
            let already_closed = is_closed_address(scheme, tail)
                || tail.match_indices('@').any(|(k, _)| {
                    let after_at = &tail[k + 1..];
                    is_closed_address(scheme, after_at)
                        || starts_with_valid_host(
                            scheme,
                            after_at.split(char::is_whitespace).next().unwrap_or_default(),
                        )
                });
            if !already_closed {
                let tail_first = tail.split(char::is_whitespace).next().unwrap_or_default();
                let tail_is_valid_host = starts_with_valid_host(scheme, tail_first);
                let tail_has_path_or_query = tail.contains(['/', '?', '#']);
                let tail_first_seg = tail.split(['/', '?', '#']).next().unwrap_or_default();
                let tail_has_non_port_colon =
                    tail_first_seg.split_once(':').is_some_and(|(u, p)| {
                        !u.is_empty() && !p.is_empty() && !p.bytes().all(|b| b.is_ascii_digit())
                    });
                let tail_plain_userinfo = !tail.is_empty()
                    && !tail_has_path_or_query
                    && !tail.contains('@')
                    && !tail.contains(char::is_whitespace);

                // Look ahead across bare continuation lines until `@host` or
                // a line that breaks out of a wrapped password. Because
                // `can_continue` stops at any line containing `address_starts`,
                // every bare line between two URLs is visited at most once (O(N)).
                for (j, &(next_start, next_end)) in lines[i + 1..].iter().enumerate() {
                    let j = i + 1 + j;
                    let next_body = text[next_start..next_end].trim_end_matches(['\r', '\n']);
                    let leading_ws =
                        next_body.len() - next_body.trim_start_matches([' ', '\t']).len();
                    let ws_end = next_body[leading_ws..]
                        .find(char::is_whitespace)
                        .map_or(next_body.len(), |pos| leading_ws + pos);
                    let mut matched_at: Option<usize> = None;

                    // Scan left-to-right within the first non-whitespace token so
                    // `@host` is selected before any `@` inside a trailing query,
                    // while still allowing password fragments containing `/`, `?`, `#`, or `@`.
                    for (rel_at, _) in next_body[leading_ws..ws_end].match_indices('@') {
                        let at_in_next = leading_ws + rel_at;
                        let after_at = &next_body[at_in_next + 1..];
                        let host_token =
                            after_at.split(char::is_whitespace).next().unwrap_or_default();
                        let host_char_ok = host_token
                            .as_bytes()
                            .first()
                            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'[');
                        if !host_char_ok {
                            continue;
                        }
                        if at_in_next == leading_ws {
                            let allow_at_start = if tail_has_path_or_query {
                                tail_has_non_port_colon
                                    || (tail_first_seg.contains(':')
                                        && starts_with_valid_host(scheme, host_token))
                            } else {
                                !tail_is_valid_host
                                    || (tail_plain_userinfo
                                        && starts_with_valid_host(scheme, host_token))
                            };
                            if allow_at_start {
                                matched_at = Some(at_in_next);
                                break;
                            }
                        } else if tail_plain_userinfo
                            && !tail_is_valid_host
                            && (starts_with_valid_host(scheme, host_token)
                                || (tail_has_non_port_colon
                                    && starts_with_single_label_host(host_token)))
                        {
                            matched_at = Some(at_in_next);
                            break;
                        }
                    }

                    if let Some(at_in_next) = matched_at {
                        merged = Some((cur_start + after, j, next_start + at_in_next));
                        break;
                    }
                    // Continue lookahead across multi-line password fragments only
                    // while lines look like bare (optionally indented) continuation tokens.
                    let trimmed_next = next_body.trim_matches([' ', '\t']);
                    let can_continue = tail_plain_userinfo
                        && !tail_is_valid_host
                        && !trimmed_next.is_empty()
                        && !trimmed_next.contains(char::is_whitespace)
                        && address_starts(trimmed_next).next().is_none();
                    if !can_continue {
                        break;
                    }
                }
            }
        }

        if let Some((prefix_end, end_line_idx, at_abs)) = merged {
            spans.push((prefix_end, at_abs));
            // Resume scanning from `@` on `end_line_idx` so another wrapped URL
            // starting later on that continuation line is still checked.
            i = end_line_idx;
            cur_start = at_abs;
        } else {
            i += 1;
            if i < lines.len() {
                cur_start = lines[i].0;
            }
        }
    }
    spans
}

/// Collapse address sign-ins split across line breaks (such as
/// `https://build:pass\n@forge.test/app.git` or
/// `https://build:line1\nline2@forge.test/app.git`) into a single redacted
/// `scheme://…@host` span before per-line address redaction runs, while
/// preserving unrelated multi-line URLs and `@scope/pkg` or email lines.
fn collapse_multiline_sign_ins_tracked(src: Tracked) -> Tracked {
    let spans = find_multiline_sign_ins(&src.text);
    if spans.is_empty() {
        return src;
    }
    let mut dst = Tracked::with_capacity(src.text.len());
    let mut cursor = 0;
    for (prefix_end, at_abs) in spans {
        dst.push_slice(&src, cursor..prefix_end);
        dst.push_ellipsis();
        cursor = at_abs;
    }
    dst.push_slice(&src, cursor..src.text.len());
    dst
}

/// Address-only secret redaction (sign-ins, queries, fragments, token-like path
/// segments), preserving original-byte provenance across lines.
fn without_address_secrets_tracked(src: Tracked) -> Tracked {
    let src = collapse_multiline_sign_ins_tracked(src);
    let mut dst = Tracked::with_capacity(src.text.len());
    let mut line_start = 0;
    for line in src.text.split_inclusive('\n') {
        let line_end = line_start + line.len();
        let line_tracked = src.slice(line_start..line_end);
        let line_tracked = without_secrets_line_tracked(line_tracked);
        dst.text.push_str(&line_tracked.text);
        dst.origin.extend(line_tracked.origin);
        line_start = line_end;
    }
    dst
}

/// Address-only secret redaction without provenance tracking.
fn without_address_secrets(said: &str) -> String {
    without_address_secrets_tracked(Tracked::new(said, 0)).text
}

/// Result of [`without_secrets_in_output_with_surviving`]: the redacted output,
/// the per-byte surviving mask over the raw input, and (when any line needed
/// JSON address unescaping) the per-line unescaped text with its own surviving
/// mask so known-secret matchers see both literal escapes and unescaped URLs.
pub(crate) struct RedactedOutput {
    pub clean: String,
    pub raw_surviving: Vec<bool>,
    pub unescaped: Option<(String, Vec<bool>)>,
}

/// [`without_secrets_in_output`], alongside surviving-byte masks for raw and
/// (when used) slash-unescaped lines.
pub(crate) fn without_secrets_in_output_with_surviving(said: &str) -> RedactedOutput {
    without_secrets_in_output_with_surviving_known(said, &[])
}

pub(crate) fn without_secrets_in_output_with_surviving_known(
    said: &str,
    known_secrets: &[String],
) -> RedactedOutput {
    let known = filter_known_secrets(known_secrets);
    let (outside, mut extra) =
        redact_non_address_secrets_tracked(Tracked::new(said, 0), true, &known);
    let mut url_secrets = CollectedSecrets::default();
    collect_url_signin_passwords(said, &mut url_secrets);
    for val in url_secrets.as_extra_list() {
        if !extra.iter().any(|existing| existing == &val) {
            extra.push(val);
        }
    }
    for secret in known {
        if !extra.iter().any(|existing| existing == &secret) {
            extra.push(secret);
        }
    }
    let outside = collapse_multiline_sign_ins_tracked(outside);
    let mut raw_stage = Tracked::with_capacity(outside.text.len());
    let mut unescaped_buf = String::with_capacity(outside.text.len());
    let mut unescaped_stage = Tracked::with_capacity(outside.text.len());
    let mut any_unescaped = false;
    let mut line_start = 0;
    let left = |s: &str| (s.chars().filter(|c| *c != '…').count(), s.chars().count());
    for line in outside.text.split_inclusive('\n') {
        let line_end = line_start + line.len();
        let line_tracked = outside.slice(line_start..line_end);
        let written = without_secrets_line_tracked(line_tracked.slice(0..line.len()));
        let plain = unescape_addresses_tracked(&written, true);
        let plain_text = plain.text.clone();
        let hidden = without_secrets_line_tracked(plain);
        let unescaped_raw = unescape_addresses_tracked(&line_tracked, true);
        let unescaped_text = unescaped_raw.text.clone();
        let read_first_raw = without_secrets_line_tracked(unescaped_raw);

        let use_read_first = left(&read_first_raw.text) < left(&hidden.text);
        let best_text = if use_read_first { &read_first_raw.text } else { &hidden.text };
        if best_text == &plain_text {
            raw_stage.text.push_str(&written.text);
            raw_stage.origin.extend(written.origin);
            let base_offset = unescaped_buf.len();
            unescaped_buf.push_str(line);
            let unesc_written = without_secrets_line_tracked(Tracked::new(line, base_offset));
            unescaped_stage.text.push_str(&unesc_written.text);
            unescaped_stage.origin.extend(unesc_written.origin);
        } else {
            any_unescaped = true;
            let chosen_raw = if use_read_first { &read_first_raw } else { &hidden };
            raw_stage.text.push_str(&chosen_raw.text);
            raw_stage.origin.extend(chosen_raw.origin.iter().copied());
            let base_offset = unescaped_buf.len();
            if use_read_first || read_first_raw.text == hidden.text {
                unescaped_buf.push_str(&unescaped_text);
                let read_first_unesc =
                    without_secrets_line_tracked(Tracked::new(&unescaped_text, base_offset));
                unescaped_stage.text.push_str(&read_first_unesc.text);
                unescaped_stage.origin.extend(read_first_unesc.origin);
            } else {
                unescaped_buf.push_str(line);
                let base_written = without_secrets_line_tracked(Tracked::new(line, base_offset));
                let base_plain = unescape_addresses_tracked(&base_written, true);
                let base_hidden = without_secrets_line_tracked(base_plain);
                unescaped_stage.text.push_str(&base_hidden.text);
                unescaped_stage.origin.extend(base_hidden.origin);
            }
        }
        line_start = line_end;
    }
    let raw_stage = redact_json_escaped_addresses_tracked(raw_stage, false);
    let (final_raw, _) = redact_non_address_secrets_tracked(raw_stage, false, &extra);
    let mut raw_surviving = vec![false; said.len()];
    for orig in final_raw.origin.into_iter().flatten() {
        raw_surviving[orig] = true;
    }
    let unescaped = any_unescaped.then(|| {
        let unescaped_stage = redact_json_escaped_addresses_tracked(unescaped_stage, false);
        let (final_unesc, _) = redact_non_address_secrets_tracked(unescaped_stage, false, &extra);
        let mut surv = vec![false; unescaped_buf.len()];
        for orig in final_unesc.origin.into_iter().flatten() {
            surv[orig] = true;
        }
        (unescaped_buf, surv)
    });
    RedactedOutput { clean: final_raw.text, raw_surviving, unescaped }
}

/// [`without_secrets_in_output`], keeping original-byte provenance for every
/// byte in the returned text (`None` for inserted `…` placeholders).
fn without_secrets_in_output_tracked_with_known(said: &str, known_secrets: &[String]) -> Tracked {
    let known = filter_known_secrets(known_secrets);
    let (outside, mut extra) =
        redact_non_address_secrets_tracked(Tracked::new(said, 0), true, &known);
    let mut url_secrets = CollectedSecrets::default();
    collect_url_signin_passwords(said, &mut url_secrets);
    for val in url_secrets.as_extra_list() {
        if !extra.iter().any(|existing| existing == &val) {
            extra.push(val);
        }
    }
    for secret in known {
        if !extra.iter().any(|existing| existing == &secret) {
            extra.push(secret);
        }
    }
    let outside = collapse_multiline_sign_ins_tracked(outside);
    let mut raw_stage = Tracked::with_capacity(outside.text.len());
    let mut line_start = 0;
    let left = |s: &str| (s.chars().filter(|c| *c != '…').count(), s.chars().count());
    for line in outside.text.split_inclusive('\n') {
        let line_end = line_start + line.len();
        let line_tracked = outside.slice(line_start..line_end);
        let written = without_secrets_line_tracked(line_tracked.slice(0..line.len()));
        let plain = unescape_addresses_tracked(&written, true);
        let plain_text = plain.text.clone();
        let hidden = without_secrets_line_tracked(plain);
        let unescaped_raw = unescape_addresses_tracked(&line_tracked, true);
        let read_first_raw = without_secrets_line_tracked(unescaped_raw);

        let use_read_first = left(&read_first_raw.text) < left(&hidden.text);
        let best_text = if use_read_first { &read_first_raw.text } else { &hidden.text };
        if best_text == &plain_text {
            raw_stage.text.push_str(&written.text);
            raw_stage.origin.extend(written.origin);
        } else {
            let chosen = if use_read_first { &read_first_raw } else { &hidden };
            raw_stage.text.push_str(&chosen.text);
            raw_stage.origin.extend(chosen.origin.iter().copied());
        }
        line_start = line_end;
    }
    let raw_stage = redact_json_escaped_addresses_tracked(raw_stage, false);
    redact_non_address_secrets_tracked(raw_stage, false, &extra).0
}

/// [`without_secrets`], treating all of `path` as one path or name rather than
/// prose: addresses do not end at spaces, quotes, angle brackets, backticks or
/// line breaks.
fn without_secrets_whole(path: &str) -> String {
    without_secrets_whole_tracked(Tracked::new(path, 0)).text
}

fn without_secrets_whole_tracked(tracked: Tracked) -> Tracked {
    let tracked = without_sign_in_and_at_secrets_tracked(tracked, true);
    hide_queries_and_tokens_tracked(tracked, true)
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
/// A preceding JSON Unicode escape for a non-scheme character (such as
/// `\u0022https` or `\u003essh`) is not part of the scheme.
fn scheme_at_end(before: &str) -> &str {
    let is_in_scheme = |c: char| c.is_ascii_alphanumeric() || "+.-".contains(c);
    let raw = before.rsplit(|c| !is_in_scheme(c)).next().unwrap_or_default();
    let prefix = &before[..before.len() - raw.len()];
    if prefix.ends_with('\\')
        && let Some(hex) = raw.strip_prefix('u').and_then(|s| s.get(..4))
        && hex.len() == 4
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
        && let Ok(code) = u16::from_str_radix(hex, 16)
        && char::from_u32(u32::from(code)).is_some_and(|c| !is_in_scheme(c))
    {
        return &raw[5..];
    }
    raw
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
/// space, or mark that none has in it (including JSON-escaped closing
/// delimiters like `\u0022`, `\u003c/`, `\u003e`, without rewriting them). Git
/// puts an address it names between apostrophes, but one can have an apostrophe
/// of its own, as in `/o'brien/`. So a trailing literal `'` (with no letter or
/// digit after it) or a JSON-escaped `\u0027` right at the end closes it.
fn address_end(text: &str) -> usize {
    let end = find_address_end_delimiter(text);
    trim_trailing_apostrophe(text, end)
}

/// If `slice` ends with a JSON-escaped apostrophe (`\+u0027`, case-insensitive),
/// returns the byte offset where that escape begins; otherwise `slice.len()`.
fn trim_trailing_escaped_apostrophe(slice: &str) -> usize {
    let end = slice.len();
    if let Some(candidate) = end.checked_sub(5).and_then(|s| slice.get(s..end))
        && candidate.starts_with('u')
        && candidate[1..].eq_ignore_ascii_case("0027")
    {
        let mut start = end - 5;
        while start > 0 && slice.as_bytes()[start - 1] == b'\\' {
            start -= 1;
        }
        if start < end - 5 {
            return start;
        }
    }
    end
}

/// Trim a trailing literal `'` (when no alphanumeric follows it before `end`)
/// or a JSON-escaped `\u0027` (with one or more backslashes) sitting directly
/// at `end`.
fn trim_trailing_apostrophe(text: &str, end: usize) -> usize {
    let slice = &text[..end];
    if let Some(quote) = slice.rfind('\'')
        && !slice[quote + 1..].contains(char::is_alphanumeric)
    {
        return quote;
    }
    trim_trailing_escaped_apostrophe(slice)
}

fn find_address_end_delimiter(text: &str) -> usize {
    let mut scan = 0;
    while scan < text.len() {
        let Some(rel) = text[scan..].find(|c: char| ends_address(c) || c == '\\') else {
            return text.len();
        };
        let pos = scan + rel;
        if text.as_bytes()[pos] != b'\\' {
            return pos;
        }
        if escaped_closes_address(&text[pos..]) {
            return pos;
        }
        let mut next = pos + 1;
        while next < text.len() && text.as_bytes()[next] == b'\\' {
            next += 1;
        }
        scan = next;
    }
    text.len()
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

/// If `text` begins with one or more backslashes followed by a JSON escape for
/// an address-syntax ASCII character (`\/` or `\uXXXX` for `:`, `/`, `@`, `?`,
/// `#`, `&`), returns `(decoded_char, consumed_bytes)`.
///
/// Prose and markup terminators (`"`, `<`, `>`, `'`, `` ` ``) are not decoded
/// into output text: turning `\u0022` into a literal `"` can break valid JSON,
/// and turning `\u003e` inside a query (`?q=x\u003ey&sig=...`) into `>` would
/// stop query redaction early.
fn escaped_address_char(text: &str) -> Option<(char, usize)> {
    let bytes = text.as_bytes();
    let mut slashes = 0;
    while slashes < bytes.len() && bytes[slashes] == b'\\' {
        slashes += 1;
    }
    if slashes == 0 || slashes >= bytes.len() {
        return None;
    }
    if bytes[slashes] == b'/' {
        return Some(('/', slashes + 1));
    }
    if bytes[slashes] == b'u' {
        let hex = text.get(slashes + 1..slashes + 5)?;
        if hex.len() == 4 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let code = u16::from_str_radix(hex, 16).ok()?;
            let ch = match code {
                0x0023 => '#',
                0x0026 => '&',
                0x002f => '/',
                0x003a => ':',
                0x003f => '?',
                0x0040 => '@',
                _ => return None,
            };
            return Some((ch, slashes + 5));
        }
    }
    None
}

/// If `text` begins with one or more backslashes followed by a JSON Unicode
/// escape for a delimiter (`"`, `'`, `<`, `>`, `` ` ``), returns
/// `(decoded_char, consumed_bytes)` for boundary recognition without rewriting
/// it into output text.
fn escaped_delimiter_char(text: &str) -> Option<(char, usize)> {
    let bytes = text.as_bytes();
    let mut slashes = 0;
    while slashes < bytes.len() && bytes[slashes] == b'\\' {
        slashes += 1;
    }
    if slashes == 0 || slashes >= bytes.len() || bytes[slashes] != b'u' {
        return None;
    }
    let hex = text.get(slashes + 1..slashes + 5)?;
    if hex.len() == 4 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        let ch = match u16::from_str_radix(hex, 16).ok()? {
            0x0022 => '"',
            0x0027 => '\'',
            0x003c => '<',
            0x003e => '>',
            0x0060 => '`',
            _ => return None,
        };
        return Some((ch, slashes + 5));
    }
    None
}

/// Whether `rest` (right after a JSON-escaped `\u0022`, `` \u0060 ``, or
/// `\u003e`) clearly leaves the address rather than continuing a structured
/// query value. Punctuation such as `,`, `;`, `:`, `)`, `]`, and `}` — as well
/// as adjacent escaped quotes (`\u0022\u0022`) or non-closing tags — is
/// deliberately excluded so JSON-, HTML-, or empty-quoted query values like
/// `?q={\u0022a\u0022:\u0022secret\u0022,\u0022b\u0022:\u0022secret2\u0022}`
/// or `?q=\u0022\u0022&customer=private-account` are never split early.
fn follows_closing_delimiter(ch: char, rest: &str) -> bool {
    let Some(first) = rest.chars().next() else {
        return true;
    };
    if first.is_whitespace() || matches!(first, '"' | '>' | '<') {
        return true;
    }
    match escaped_delimiter_char(rest) {
        Some(('>', len)) if ch == '"' => {
            let after = &rest[len..];
            !after.starts_with(['&', '='])
                && !matches!(escaped_address_char(after), Some(('&', _)))
                && !matches!(escaped_delimiter_char(after), Some(('"' | '\'', _)))
        }
        Some(('<', len)) => strip_escaped_slash(&rest[len..]).is_some(),
        _ => false,
    }
}

/// Whether `text` begins with a JSON-escaped delimiter (`\u0022`, `\u0060`,
/// `\u003e`, or `\u003c/` closing a tag) that closes an address in prose
/// without being rewritten into output text. Apostrophes (`\u0027`) are left
/// out because `'` can appear inside URL paths (such as `/items',old/...`).
/// Refuses to stop inside query expressions such as `?q=x\u003ey&sig=...`,
/// `?q=\u0022a\u0022&sig=...`, or `?q=\u0022\u0022&pin=...`.
fn escaped_closes_address(text: &str) -> bool {
    let Some((ch, len)) = escaped_delimiter_char(text) else {
        return false;
    };
    let rest = &text[len..];
    match ch {
        '"' | '`' | '>' => follows_closing_delimiter(ch, rest),
        '<' => strip_escaped_slash(rest).is_some(),
        _ => false,
    }
}

fn escaped_colon_len(text: &str) -> Option<usize> {
    if text.starts_with(':') {
        return Some(1);
    }
    match escaped_address_char(text) {
        Some((':', len)) => Some(len),
        _ => None,
    }
}

fn strip_escaped_slash(text: &str) -> Option<&str> {
    if let Some(rest) = text.strip_prefix('/') {
        return Some(rest);
    }
    match escaped_address_char(text) {
        Some(('/', len)) => Some(&text[len..]),
        _ => None,
    }
}

/// Where the `://` (or known `scheme:/`) at `colon` ends, its colon or slashes
/// JSON-escaped (`\/`, `\u002f`, `\u003a`, ...) or not.
fn escaped_address_after(text: &str, colon: usize) -> Option<usize> {
    let colon_len = escaped_colon_len(&text[colon..])?;
    let after_one = strip_escaped_slash(&text[colon + colon_len..])?;
    if let Some(after_two) = strip_escaped_slash(after_one) {
        return Some(text.len() - after_two.len());
    }
    is_single_slash_scheme(scheme_at_end(&text[..colon])).then_some(text.len() - after_one.len())
}

/// Next `(colon, after)` of an address prefix (`://` or known `scheme:/`,
/// JSON-escaped or not) starting at or after `scan`.
fn find_next_escaped_address(text: &str, mut scan: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    while scan < bytes.len() {
        let rel = text[scan..].find([':', '\\'])?;
        let pos = scan + rel;
        if let Some(after) = escaped_address_after(text, pos) {
            return Some((pos, after));
        }
        if bytes[pos] == b'\\' {
            let mut next = pos + 1;
            while next < bytes.len() && bytes[next] == b'\\' {
                next += 1;
            }
            scan = next;
        } else {
            scan = pos + 1;
        }
    }
    None
}

/// Where the `://` (or known `scheme:/`) of the first address in `text` ends,
/// its colon or slashes JSON-escaped (`\/`, `\u002f`, `\u003a`, ...) or not.
pub fn first_address_prefix_end(text: &str) -> Option<usize> {
    find_next_escaped_address(text, 0).map(|(_, after)| after)
}

/// Where the `://` (or known `scheme:/`) at literal `colon` ends, its slashes
/// escaped with `\` or not.
fn slash_escaped_address_after(text: &str, colon: usize) -> Option<usize> {
    let after_one = text[colon + 1..].trim_start_matches('\\').strip_prefix('/')?;
    if let Some(after_two) = after_one.trim_start_matches('\\').strip_prefix('/') {
        return Some(text.len() - after_two.len());
    }
    is_single_slash_scheme(scheme_at_end(&text[..colon])).then_some(text.len() - after_one.len())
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
        if slash_escaped_address_after(text, colon).is_none() {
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

fn is_valid_url_scheme(scheme: &str) -> bool {
    !scheme.is_empty()
        && scheme.as_bytes()[0].is_ascii_alphabetic()
        && scheme.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// The address of a page, and nothing else, without its sign-in, its query and
/// fragment, the parts of its path that look like a token, or non-address
/// secrets (such as `Authorization: Bearer …` or `Authorization: Basic …`).
/// Where its sign-in can be is known, so an `@` further on stays:
/// `/package/@types/node`. Another address in its path
/// (`web.archive.org/web/…/https://…`) loses its own too.
pub fn page_without_secrets(url: &str) -> String {
    let Some((scheme, rest)) =
        url.split_once("://").filter(|(scheme, _)| is_valid_url_scheme(scheme))
    else {
        return without_secrets_in_output(url);
    };
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    let (address, asked) = rest.split_at(end);
    let mut address = address.to_owned();
    // As a browser reads it: `\` is `/`, and more of them than two say nothing.
    if ["http", "https"].iter().any(|web| scheme.eq_ignore_ascii_case(web)) {
        address = address.replace('\\', "/").trim_start_matches('/').to_owned();
    }
    let mut parts: Vec<std::borrow::Cow<'_, str>> = Vec::new();
    let mut collected = CollectedSecrets::default();
    // Whether a sign-in can be next: of this address, or of one within.
    let mut is_start = true;
    let mut offset = 0usize;
    for (at, part) in address.split('/').enumerate() {
        let tail = &address[offset..];
        offset += part.len() + 1;
        let has_percent = part.contains('%');
        let read: std::borrow::Cow<'_, str> = if has_percent {
            std::borrow::Cow::Owned(percent_decode(part))
        } else {
            std::borrow::Cow::Borrowed(part)
        };
        let mut spanning_header = false;
        let cleaned = match part.rsplit_once('@') {
            _ if at > 0 && looks_like_token(part) => std::borrow::Cow::Borrowed("…"),
            Some((_, host)) if is_start => std::borrow::Cow::Borrowed(host),
            _ if read.contains('@') && (is_start || read.contains("://")) => {
                std::borrow::Cow::Borrowed("…")
            }
            _ if at > 0 => {
                // Only inspect the remaining path tail when *this* segment
                // itself carries an unquoted secret header right up to its
                // trailing `/` (e.g. `Authorization: Basic dXNl/cjpwYXNz`),
                // keeping normal paths strictly linear and leaving later
                // segments (quoted fields, headers, nested URLs) intact.
                let has_more = tail.len() > part.len();
                let mut raw_spans_slash = false;
                if has_more && part.contains(':') {
                    let mut seg_headers = Vec::new();
                    find_secret_headers_and_json_fields(part, &mut seg_headers);
                    raw_spans_slash = seg_headers
                        .iter()
                        .any(|r| part[r.end..].bytes().all(|b| matches!(b, b' ' | b'\t')));
                }
                let mut decoded_spans_slash = false;
                if !raw_spans_slash && has_more && has_percent && read.contains(':') {
                    let mut seg_headers = Vec::new();
                    find_secret_headers_and_json_fields(&read, &mut seg_headers);
                    decoded_spans_slash = seg_headers
                        .iter()
                        .any(|r| read[r.end..].bytes().all(|b| matches!(b, b' ' | b'\t')));
                }
                if raw_spans_slash {
                    let mut tail_headers = Vec::new();
                    find_secret_headers_and_json_fields(tail, &mut tail_headers);
                    if tail_headers.iter().any(|r| {
                        r.start < part.len()
                            && r.end > part.len()
                            && tail[r.end..].bytes().all(|b| matches!(b, b' ' | b'\t'))
                    }) {
                        spanning_header = true;
                        let (hidden, seg_secrets) =
                            redact_non_address_secrets_split(tail, false, &[]);
                        collected.merge_from(seg_secrets);
                        std::borrow::Cow::Owned(hidden)
                    } else {
                        let (hidden, seg_secrets) =
                            redact_non_address_secrets_split(part, false, &[]);
                        collected.merge_from(seg_secrets);
                        if hidden == part {
                            std::borrow::Cow::Borrowed(part)
                        } else {
                            std::borrow::Cow::Owned(hidden)
                        }
                    }
                } else if decoded_spans_slash {
                    let decoded_tail = percent_decode(tail);
                    let mut tail_headers = Vec::new();
                    find_secret_headers_and_json_fields(&decoded_tail, &mut tail_headers);
                    if tail_headers.iter().any(|r| {
                        r.start < read.len()
                            && r.end > read.len()
                            && decoded_tail[r.end..].bytes().all(|b| matches!(b, b' ' | b'\t'))
                    }) {
                        spanning_header = true;
                        let (_, seg_secrets) =
                            redact_non_address_secrets_split(&decoded_tail, false, &[]);
                        collected.merge_from(seg_secrets);
                        std::borrow::Cow::Borrowed("…")
                    } else {
                        let (hidden_read, seg_secrets) =
                            redact_non_address_secrets_split(&read, false, &[]);
                        if hidden_read != read.as_ref() {
                            collected.merge_from(seg_secrets);
                            std::borrow::Cow::Borrowed("…")
                        } else {
                            std::borrow::Cow::Borrowed(part)
                        }
                    }
                } else if has_percent && read.as_ref() != part {
                    let (hidden_read, seg_secrets) =
                        redact_non_address_secrets_split(&read, false, &[]);
                    if hidden_read != read.as_ref() {
                        collected.merge_from(seg_secrets);
                        std::borrow::Cow::Borrowed("…")
                    } else {
                        let (hidden, seg_secrets) =
                            redact_non_address_secrets_split(part, false, &[]);
                        collected.merge_from(seg_secrets);
                        if hidden == part {
                            std::borrow::Cow::Borrowed(part)
                        } else {
                            std::borrow::Cow::Owned(hidden)
                        }
                    }
                } else {
                    let (hidden, seg_secrets) = redact_non_address_secrets_split(part, false, &[]);
                    collected.merge_from(seg_secrets);
                    if hidden == part {
                        std::borrow::Cow::Borrowed(part)
                    } else {
                        std::borrow::Cow::Owned(hidden)
                    }
                }
            }
            _ => std::borrow::Cow::Borrowed(part),
        };
        parts.push(cleaned);
        if spanning_header {
            break;
        }
        // One slash can have been lost of an address within: `https:/name`.
        is_start = part.ends_with(':') || part.is_empty() && is_start && at > 0;
    }
    let extra = collected.as_extra_list();
    if !extra.is_empty() {
        for part in parts.iter_mut().skip(1) {
            if part.contains('%') {
                let read = percent_decode(part);
                if read != part.as_ref()
                    && redact_non_address_secrets(&read, false, &extra).0 != read
                {
                    *part = std::borrow::Cow::Borrowed("…");
                }
            }
        }
    }
    let formatted = format!("{scheme}://{}", without_query_and_tokens(&(parts.join("/") + asked)));
    redact_non_address_secrets(&formatted, false, &extra).0
}

/// Secret values extracted while redacting one piece of text, keeping ordinary
/// secret assignments/headers/flags separate from deferred URL query
/// parameters.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct CollectedSecrets {
    ordinary: Vec<String>,
    deferred: Vec<String>,
    seen: std::collections::HashSet<String>,
}

impl std::fmt::Debug for CollectedSecrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CollectedSecrets")
            .field("ordinary_len", &self.ordinary.len())
            .field("deferred_len", &self.deferred.len())
            .finish()
    }
}

impl CollectedSecrets {
    pub fn is_empty(&self) -> bool {
        self.ordinary.is_empty() && self.deferred.is_empty()
    }

    fn push_ordinary(&mut self, val: &str) {
        if self.seen.insert(val.to_owned()) {
            self.ordinary.push(val.to_owned());
        }
    }

    fn push_deferred(&mut self, val: &str) {
        if self.seen.insert(val.to_owned()) {
            self.deferred.push(val.to_owned());
        }
    }

    pub fn merge_from(&mut self, other: Self) {
        for val in other.ordinary {
            self.push_ordinary(&val);
        }
        for val in other.deferred {
            self.push_deferred(&val);
        }
    }

    pub(crate) fn as_extra_list(&self) -> Vec<String> {
        self.ordinary.iter().chain(&self.deferred).cloned().collect()
    }
}

fn collect_userinfo_password(userinfo: &str, out: &mut CollectedSecrets) {
    if let Some((_user, raw_pass)) = userinfo.split_once(':') {
        if is_trackable_secret_value(raw_pass) {
            out.push_ordinary(raw_pass);
        }
        let decoded = percent_decode(raw_pass);
        if decoded != raw_pass && is_trackable_secret_value(&decoded) {
            out.push_ordinary(&decoded);
        }
    } else if is_trackable_secret_value(userinfo) && looks_like_token(userinfo) {
        out.push_ordinary(userinfo);
    }
}

/// Collect trackable passwords from URL sign-ins (`scheme://user:pass@host`)
/// in `text` (including line-wrapped, slash-unescaped, multi-level
/// JSON-decoded, and escape-stripped views) before address redaction strips
/// them, so bare repeats in the same field or a sibling field are masked too.
fn collect_url_signin_passwords(text: &str, out: &mut CollectedSecrets) {
    let mut scan_str = |s: &str| {
        for line in s.split('\n') {
            for start in address_starts(line) {
                let rest = &line[start.after..];
                let auth_end = rest
                    .find(|c: char| ends_address(c) || matches!(c, '/' | '?' | '#'))
                    .unwrap_or(rest.len());
                let authority = &rest[..auth_end];
                let Some((userinfo, _host)) = authority.rsplit_once('@') else {
                    continue;
                };
                collect_userinfo_password(userinfo, out);
            }
        }
        for (prefix_end, at_abs) in find_multiline_sign_ins(s) {
            let unwrapped: String = s[prefix_end..at_abs]
                .split('\n')
                .enumerate()
                .map(|(idx, part)| {
                    let part = part.trim_end_matches('\r');
                    if idx == 0 {
                        part.trim_end_matches([' ', '\t'])
                    } else {
                        part.trim_matches([' ', '\t'])
                    }
                })
                .collect();
            collect_userinfo_password(&unwrapped, out);
        }
    };
    scan_str(text);
    if text.contains("\\/") {
        scan_str(&unescape_addresses(text, true));
    }
    if text.contains("\\u") {
        let mut views: Vec<TextView<'_>> = Vec::with_capacity(JSON_DECODE_LEVELS);
        for _ in 0..JSON_DECODE_LEVELS {
            let decoded = match views.last() {
                None => TextView::Raw(text).json_decoded(),
                Some(prev) => prev.json_decoded(),
            };
            let Some(decoded) = decoded else { break };
            scan_str(decoded.text());
            if decoded.text().contains("\\/") {
                scan_str(&unescape_addresses(decoded.text(), true));
            }
            views.push(decoded);
        }
    }
    if has_escapes_or_controls(text)
        && let Some(stripped) = TextView::Raw(text).map_with(sanitize_next)
    {
        scan_str(stripped.text());
    }
}

fn filter_known_secrets(known_secrets: &[String]) -> Vec<String> {
    let mut known: Vec<String> = Vec::new();
    let mut push_known = |val: &str| {
        if val.len() <= 4096
            && val.chars().count() >= 4
            && !is_benign_value(val)
            && !is_bare_address_prefix(val)
            && !known.iter().any(|existing| existing == val)
        {
            known.push(val.to_owned());
        }
    };
    for secret in known_secrets {
        push_known(secret);
        let trimmed = secret.trim();
        if trimmed != secret {
            push_known(trimmed);
        }
    }
    known
}

/// [`without_secrets_in_output`], also returning the secret values extracted
/// from `said` so a sibling field (such as a later launch error) can redact
/// bare copies of those secrets too.
pub fn without_secrets_in_output_collecting(said: &str) -> (String, CollectedSecrets) {
    let (outside, mut collected) = redact_non_address_secrets_split(said, true, &[]);
    collect_url_signin_passwords(said, &mut collected);
    let pass1_extra = collected.as_extra_list();
    let outside = collapse_multiline_sign_ins_tracked(Tracked::new(&outside, 0)).text;
    let addresses: String = outside
        .split_inclusive('\n')
        .map(|line| hide_with_unescaped(line, true, without_address_secrets))
        .collect();
    let json_addresses =
        redact_json_escaped_addresses_tracked(Tracked::new(&addresses, 0), false).text;
    let (final_text, second) =
        redact_non_address_secrets_split(&json_addresses, false, &pass1_extra);
    collected.merge_from(second);
    (final_text, collected)
}

/// [`without_secrets_in_output`], additionally masking bare copies of secrets
/// previously extracted from a related field (such as a prepare script error).
pub fn without_secrets_in_output_with_extra(
    said: &str,
    extra_secrets: &CollectedSecrets,
) -> String {
    if extra_secrets.is_empty() {
        return without_secrets_in_output(said);
    }
    let extra_in = extra_secrets.as_extra_list();
    let (outside, mut collected) = redact_non_address_secrets_split(said, true, &extra_in);
    collect_url_signin_passwords(said, &mut collected);
    let mut seen_pass2: std::collections::HashSet<String> = extra_in.iter().cloned().collect();
    let mut pass2_extra = extra_in;
    for val in collected.as_extra_list() {
        if seen_pass2.insert(val.clone()) {
            pass2_extra.push(val);
        }
    }
    let outside = collapse_multiline_sign_ins_tracked(Tracked::new(&outside, 0)).text;
    let addresses: String = outside
        .split_inclusive('\n')
        .map(|line| hide_with_unescaped(line, true, without_address_secrets))
        .collect();
    let json_addresses =
        redact_json_escaped_addresses_tracked(Tracked::new(&addresses, 0), false).text;
    let (final_text, second) =
        redact_non_address_secrets_split(&json_addresses, false, &pass2_extra);
    collected.merge_from(second);
    final_text
}

/// Like [`without_secrets_in_output`], also redacting known configured secret
/// values (such as forwarded Keychain variables) even when a diagnostic quotes
/// a value on its own without a recognizable header, assignment, or token
/// prefix. Very short (`< 4` characters) and benign flag-like values are
/// skipped so ordinary error text is not corrupted.
pub fn without_secrets_in_output_with_known(said: &str, known_secrets: &[String]) -> String {
    let known = filter_known_secrets(known_secrets);
    let (outside, mut extra) = redact_non_address_secrets(said, true, &known);
    let mut url_secrets = CollectedSecrets::default();
    collect_url_signin_passwords(said, &mut url_secrets);
    let mut seen: std::collections::HashSet<String> = extra.iter().cloned().collect();
    for secret in url_secrets.as_extra_list().into_iter().chain(known) {
        if seen.insert(secret.clone()) {
            extra.push(secret);
        }
    }
    let outside = collapse_multiline_sign_ins_tracked(Tracked::new(&outside, 0)).text;
    let addresses: String = outside
        .split_inclusive('\n')
        .map(|line| hide_with_unescaped(line, true, without_address_secrets))
        .collect();
    let json_addresses =
        redact_json_escaped_addresses_tracked(Tracked::new(&addresses, 0), false).text;
    redact_non_address_secrets(&json_addresses, false, &extra).0
}

/// [`without_secrets`], for what a script printed, or a name that can be
/// anything: also of an address written with `https:\/\/` (or `https:\/`) or
/// JSON Unicode escapes (`https:\u002f\u002f`, `\u003a`, `\u0040`, `\u003f`,
/// `\u0023`, ...), as JSON may have it, which that would not know for one.
/// One with nothing to hide stays as it was written.
pub fn without_secrets_in_output(said: &str) -> String {
    without_secrets_in_output_collecting(said).0
}

/// Extract secrets from a search query or source target (including
/// up to two layers of percent-encoding such as `apikey%3Ddemo-pass` or
/// `apikey%253Ddemo-pass`, and URL sign-ins) so sibling Sources rows can mask
/// bare copies too.
pub fn collect_search_query_secrets(query: &str, out: &mut CollectedSecrets) {
    let (_, raw_secrets) = without_secrets_in_output_collecting(query);
    out.merge_from(raw_secrets);
    let mut current = std::borrow::Cow::Borrowed(query);
    for _ in 0..2 {
        if !current.contains('%') {
            break;
        }
        let decoded = percent_decode(&current);
        if decoded == current {
            break;
        }
        let (_, dec_secrets) = without_secrets_in_output_collecting(&decoded);
        out.merge_from(dec_secrets);
        current = std::borrow::Cow::Owned(decoded);
    }
}

/// Redact secrets from a search query shown or opened in Sources, also
/// catching percent-encoded credentials (up to two encoding layers, such as
/// `apikey%3Ddemo-pass`, `apikey%253Ddemo-pass`, or
/// `Authorization%3A%20Basic%20...`) and bare copies of secrets extracted from
/// sibling Sources rows in the same session.
pub fn without_secrets_in_search_query(query: &str, extra_secrets: &CollectedSecrets) -> String {
    let clean = without_secrets_in_output_with_extra(query, extra_secrets);
    if !clean.contains('%') {
        return clean;
    }
    let mut out = String::with_capacity(clean.len());
    let mut pos = 0;
    let mut changed = false;
    let mut token_secrets = CollectedSecrets::default();
    while pos < clean.len() {
        if let Some(ws) = clean[pos..].chars().next().filter(|c| c.is_whitespace()) {
            out.push(ws);
            pos += ws.len_utf8();
            continue;
        }
        let end = clean[pos..].find(char::is_whitespace).map_or(clean.len(), |rel| pos + rel);
        let tok = &clean[pos..end];
        let mut replaced = false;
        if tok.contains('%') {
            let mut cur = std::borrow::Cow::Borrowed(tok);
            for _ in 0..2 {
                if !cur.contains('%') {
                    break;
                }
                let dec = percent_decode(&cur);
                if dec == cur {
                    break;
                }
                let (_, extracted) = without_secrets_in_output_collecting(&dec);
                token_secrets.merge_from(extracted);
                let dec_clean = without_secrets_in_output_with_extra(&dec, extra_secrets);
                if dec_clean != dec {
                    out.push_str(&dec_clean);
                    changed = true;
                    replaced = true;
                    break;
                }
                cur = std::borrow::Cow::Owned(dec);
            }
        }
        if !replaced {
            out.push_str(tok);
        }
        pos = end;
    }
    let merged = if token_secrets.is_empty() {
        std::borrow::Cow::Borrowed(extra_secrets)
    } else {
        let mut merged = extra_secrets.clone();
        merged.merge_from(token_secrets);
        std::borrow::Cow::Owned(merged)
    };
    let candidate =
        if changed { without_secrets_in_output_with_extra(&out, merged.as_ref()) } else { clean };
    let mut cur = std::borrow::Cow::Borrowed(candidate.as_str());
    for _ in 0..2 {
        if !cur.contains('%') {
            break;
        }
        let dec = percent_decode(&cur);
        if dec == cur {
            break;
        }
        let dec_clean = without_secrets_in_output_with_extra(&dec, merged.as_ref());
        if dec_clean != dec {
            return dec_clean;
        }
        cur = std::borrow::Cow::Owned(dec);
    }
    candidate
}

/// Apply [`without_secrets_in_output`] across a group of related fields from
/// one record (such as `prepareError` and `launchError`, or `error` and
/// `warning`), sharing extracted secret values across sibling fields so a
/// credential labeled in one field is also masked if repeated bare in another.
/// Returns `true` if any field changed.
pub fn without_secrets_in_output_fields(fields: &mut [&mut String]) -> bool {
    without_secrets_in_output_fields_with_extra(fields, &CollectedSecrets::default())
}

/// Like [`without_secrets_in_output_fields`], also applying any secret values
/// already extracted from an earlier stage (such as a local prepare script).
pub fn without_secrets_in_output_fields_with_extra(
    fields: &mut [&mut String],
    extra_secrets: &CollectedSecrets,
) -> bool {
    if fields.is_empty() {
        return false;
    }
    if fields.len() == 1 {
        let clean = without_secrets_in_output_with_extra(fields[0], extra_secrets);
        if clean != *fields[0] {
            *fields[0] = clean;
            return true;
        }
        return false;
    }
    let mut first_pass: Vec<String> = Vec::with_capacity(fields.len());
    let mut shared = extra_secrets.clone();
    for field in fields.iter() {
        let (clean, extracted) = without_secrets_in_output_collecting(field);
        first_pass.push(clean);
        shared.merge_from(extracted);
    }
    let mut changed = false;
    for (field, first) in fields.iter_mut().zip(first_pass) {
        let clean = if shared.is_empty() {
            first
        } else {
            // Re-run on the original field text so overlapping credentials
            // across sibling fields merge cleanly before replacement.
            without_secrets_in_output_with_extra(field, &shared)
        };
        if clean != **field {
            **field = clean;
            changed = true;
        }
    }
    changed
}

/// Like [`without_secrets_in_output`], for plain text carried in labels or
/// shown to agents: strips terminal escape sequences and control characters
/// (keeping bare `\r` intact while normalizing `\r\n`), intersects the
/// surviving bytes of both the escape-stripped and raw redaction passes (so
/// neither escapes inside URLs/repeated secrets nor malformed CSI sequences
/// before a scheme or header can weaken redaction), checks `\r`-collapsed
/// projections for carriage returns inside sign-ins or schemes, and finally
/// turns any remaining bare `\r` into `\n`.
pub fn without_secrets_in_plain_output(said: &str) -> String {
    without_secrets_in_plain_output_with_known(said, &[])
}

/// Like [`without_secrets_in_plain_output`], also hiding known configured
/// secret values (such as forwarded Keychain variables).
pub fn without_secrets_in_plain_output_with_known(said: &str, known_secrets: &[String]) -> String {
    without_secrets_in_plain_output_with_known_and_ranges(said, known_secrets, &[], &[])
}

/// Like [`without_secrets_in_plain_output_with_known`], also masking bare
/// copies of secrets previously collected into `extra_secrets`.
pub fn without_secrets_in_plain_output_with_known_and_extra(
    said: &str,
    known_secrets: &[String],
    extra_secrets: &CollectedSecrets,
) -> String {
    if extra_secrets.is_empty() {
        return without_secrets_in_plain_output_with_known(said, known_secrets);
    }
    let mut combined: Vec<String> = known_secrets.to_vec();
    let mut seen: std::collections::HashSet<String> = combined.iter().cloned().collect();
    for val in extra_secrets.as_extra_list() {
        if seen.insert(val.clone()) {
            combined.push(val);
        }
    }
    without_secrets_in_plain_output_with_known(said, &combined)
}

/// Like [`without_secrets_in_plain_output_with_known`], additionally masking
/// every byte range in `extra_hidden` (byte offsets into `said`) in parallel
/// with output redaction so neither pass can remove a label, CLI flag, or URL
/// delimiter needed by the other. Any `(range, ch)` in `delim_rewrites`
/// normalizes only those exact surviving bytes (e.g. a matched `%40` -> `@`)
/// before a final output-redaction pass when any rewrite applied.
pub(crate) fn without_secrets_in_plain_output_with_known_and_ranges(
    said: &str,
    known_secrets: &[String],
    extra_hidden: &[Range<usize>],
    delim_rewrites: &[(Range<usize>, char)],
) -> String {
    let apply_extra = |surviving: &mut [bool]| {
        for range in extra_hidden {
            let start = range.start.min(surviving.len());
            let end = range.end.min(surviving.len());
            if start < end {
                surviving[start..end].fill(false);
            }
        }
    };
    let rewrite_map: Vec<Option<(usize, char)>> = if delim_rewrites.is_empty() {
        Vec::new()
    } else {
        let mut map = vec![None; said.len()];
        for (range, ch) in delim_rewrites {
            let start = range.start.min(map.len());
            let end = range.end.min(map.len());
            if start < end {
                for slot in &mut map[start..end] {
                    if slot.is_none() {
                        *slot = Some((start, *ch));
                    }
                }
            }
        }
        map
    };
    let rewrite_at =
        |orig: usize| -> Option<(usize, char)> { rewrite_map.get(orig).copied().flatten() };
    let mut any_rewritten = false;
    let hidden = match TextView::Raw(said).map_with(strip_preserving_cr_next) {
        None if extra_hidden.is_empty() && delim_rewrites.is_empty() => {
            without_secrets_in_output_with_known(said, known_secrets)
        }
        None => {
            let raw_tracked = without_secrets_in_output_tracked_with_known(said, known_secrets);
            let mut extra_mask = vec![true; said.len()];
            apply_extra(&mut extra_mask);
            let mut out = String::with_capacity(raw_tracked.text.len());
            let mut in_redacted = false;
            let mut active_rewrite: Option<usize> = None;
            for (idx, ch) in raw_tracked.text.char_indices() {
                let redacted = match raw_tracked.origin[idx] {
                    None => true,
                    Some(orig) => !extra_mask[orig],
                };
                if redacted {
                    active_rewrite = None;
                    if !in_redacted {
                        out.push('…');
                        in_redacted = true;
                    }
                } else {
                    in_redacted = false;
                    if let Some(orig) = raw_tracked.origin[idx]
                        && let Some((start, repl)) = rewrite_at(orig)
                    {
                        if active_rewrite != Some(start) {
                            out.push(repl);
                            active_rewrite = Some(start);
                            any_rewritten = true;
                        }
                    } else {
                        active_rewrite = None;
                        out.push(ch);
                    }
                }
            }
            out
        }
        Some(TextView::Mapped { text: plain, starts, ends }) => {
            let raw_tracked = without_secrets_in_output_tracked_with_known(said, known_secrets);
            let mut raw_surviving = vec![false; said.len()];
            for orig in raw_tracked.origin.into_iter().flatten() {
                raw_surviving[orig] = true;
            }
            apply_extra(&mut raw_surviving);
            let plain_tracked = without_secrets_in_output_tracked_with_known(&plain, known_secrets);
            let mut out = String::with_capacity(plain_tracked.text.len());
            let mut in_redacted = false;
            let mut active_rewrite: Option<usize> = None;
            for (idx, ch) in plain_tracked.text.char_indices() {
                let redacted = match plain_tracked.origin[idx] {
                    None => true,
                    Some(j) => !raw_surviving[starts[j]..ends[j]].iter().all(|&s| s),
                };
                if redacted {
                    active_rewrite = None;
                    if !in_redacted {
                        out.push('…');
                        in_redacted = true;
                    }
                } else {
                    in_redacted = false;
                    if let Some(j) = plain_tracked.origin[idx]
                        && let Some((start, repl)) = rewrite_at(starts[j])
                    {
                        if active_rewrite != Some(start) {
                            out.push(repl);
                            active_rewrite = Some(start);
                            any_rewritten = true;
                        }
                    } else {
                        active_rewrite = None;
                        out.push(ch);
                    }
                }
            }
            out
        }
        Some(TextView::Raw(_)) => unreachable!(),
    };
    let hidden = if any_rewritten {
        without_secrets_in_output_with_known(&hidden, known_secrets)
    } else {
        hidden
    };
    if !hidden.contains('\r') {
        return hidden;
    }
    let mut out = String::with_capacity(hidden.len());
    for line in hidden.split_inclusive('\n') {
        if !line.contains('\r') {
            out.push_str(line);
            continue;
        }
        // A bare `\r` can split a scheme (`https:\r//user:pass@host`) or keyword
        // (`Bea\rrer tok`). Scan a `\r`-free projection and map only the
        // redacted byte spans back onto `line`, keeping unrelated `\r` breaks
        // intact before converting them into `\n`.
        let mut collapsed_bytes = Vec::with_capacity(line.len());
        let mut orig_pos = Vec::with_capacity(line.len());
        for (idx, byte) in line.bytes().enumerate() {
            if byte != b'\r' {
                collapsed_bytes.push(byte);
                orig_pos.push(idx);
            }
        }
        // `line` is valid UTF-8 and we only removed ASCII `0x0D`, so
        // `collapsed_bytes` is valid UTF-8 with byte-for-byte provenance in
        // `orig_pos`.
        let collapsed = String::from_utf8(collapsed_bytes).unwrap();
        let redacted_collapsed =
            without_secrets_in_output_with_surviving_known(&collapsed, known_secrets);
        let mut ranges: Vec<(Range<usize>, bool)> = Vec::new();
        let mut at = 0;
        let surv = &redacted_collapsed.raw_surviving;
        while at < surv.len() {
            if surv[at] {
                at += 1;
                continue;
            }
            let start = at;
            while at < surv.len() && !surv[at] {
                at += 1;
            }
            let orig_start = orig_pos[start];
            let orig_end = orig_pos[at - 1] + 1;
            let span = &line[orig_start..orig_end];
            if span == "…" {
                continue;
            }
            // Backslashes immediately before `/` are dropped by address slash
            // unescaping (`\/` -> `/`), not replaced by a redaction ellipsis.
            let is_slash_escape =
                span.bytes().all(|b| b == b'\\') && line[orig_end..].starts_with('/');
            ranges.push((orig_start..orig_end, !is_slash_escape));
        }
        let line_redacted = if ranges.is_empty() {
            line.to_owned()
        } else {
            let mut buf = String::with_capacity(line.len());
            let mut pos = 0;
            for (range, emit_ellipsis) in ranges {
                buf.push_str(&line[pos..range.start]);
                if emit_ellipsis {
                    buf.push('…');
                }
                pos = range.end;
            }
            buf.push_str(&line[pos..]);
            buf
        };
        out.push_str(&without_secrets_in_output_with_known(
            &line_redacted.replace('\r', "\n"),
            known_secrets,
        ));
    }
    out
}

/// Like [`without_secrets_in_plain_output`] for a standalone path or name
/// (such as a worktree name): runs both prose/output redaction and whole-path
/// address redaction against the original text, hides any byte redacted by
/// either pass (so neither pass can strip a delimiter or marker needed by the
/// other), and strips terminal escape sequences and control characters.
pub fn without_secrets_in_plain_path(path: &str) -> String {
    let prose = without_secrets_in_output_with_surviving(path);
    let path_surv = without_secrets_in_path_surviving(path);
    let mut combined = String::with_capacity(path.len());
    let mut at = 0;
    while at < path.len() {
        let kept = prose.raw_surviving[at] && path_surv[at];
        if kept {
            let ch = path[at..].chars().next().unwrap();
            combined.push(ch);
            at += ch.len_utf8();
        } else {
            let start = at;
            while at < path.len() && !(prose.raw_surviving[at] && path_surv[at]) {
                let ch = path[at..].chars().next().unwrap();
                at += ch.len_utf8();
            }
            let span = &path[start..at];
            let is_slash_escape = span.bytes().all(|b| b == b'\\') && path[at..].starts_with('/');
            if !is_slash_escape {
                combined.push('…');
            }
        }
    }
    let cleaned = without_secrets_in_plain_output(&combined);
    redact_slash_separated_headers(&cleaned)
}

/// The names of several folders shown together, given their paths: what comes
/// before a name can tell that it is a secret. One that a path gives away is hidden
/// in the other names too.
pub fn names_without_secrets(paths: &[&str]) -> String {
    let told = SharedSecrets::told_in(paths);
    paths.iter().map(|path| told.hide_in_name_of(path)).collect::<Vec<_>>().join(", ")
}

/// The name of something, such as a machine, on its own.
pub fn without_secrets_in_name(name: &str) -> String {
    SharedSecrets::told_in(&[name]).hide_in_name(name)
}

/// The secrets that names or paths shown beside each other give away, each of which
/// can be in another one that does not tell it to be one.
pub struct SharedSecrets(Vec<String>);

impl SharedSecrets {
    pub fn told_in(texts: &[&str]) -> SharedSecrets {
        let mut shared = CollectedSecrets::default();
        for text in texts {
            shared.merge_from(without_secrets_in_output_collecting(text).1);
            // A flag or a key counts at the start of a text, which a name can be.
            let can_tell = |part: &&str| part.contains([' ', '\t', '=', ':']);
            for part in text.split('/').filter(can_tell).filter(|part| part != text) {
                shared.merge_from(without_secrets_in_output_collecting(part).1);
            }
        }
        SharedSecrets(shared.as_extra_list())
    }

    /// To be hidden in other text too ([`without_secrets_in_plain_output_with_known`]).
    pub fn values(&self) -> &[String] {
        &self.0
    }

    /// A whole name, as [`without_secrets_in_plain_path`] has it and without these.
    pub fn hide_in_name(&self, name: &str) -> String {
        let name = without_secrets_in_plain_path(name);
        let name = without_secrets_in_plain_output_with_known(&name, &self.0);
        let mut tokens = Vec::new();
        find_known_tokens_in(&name, true, &mut tokens);
        let mut shown = name.clone();
        for token in tokens.into_iter().rev() {
            shown.replace_range(token, "…");
        }
        shown
    }

    /// The name of the file or folder at `path`.
    pub fn hide_in_name_of(&self, path: &str) -> String {
        let at = path.rfind('/').map_or(0, |slash| slash + 1);
        // One with a `/` in it can begin in the folders above and end in the name.
        let ends = self.0.iter().filter(|secret| secret.contains('/')).flat_map(|secret| {
            path.match_indices(secret.as_str()).map(|(start, secret)| (start, start + secret.len()))
        });
        match ends.filter(|(start, end)| *start < at && *end > at).map(|(_, end)| end).max() {
            Some(end) => format!("…{}", self.hide_in_name(&path[end..])),
            None => {
                let path = without_secrets_in_plain_path(path);
                // On the name alone, which can be all that shows a secret in it to be one.
                self.hide_in_name(path.rsplit('/').next().unwrap_or_default())
            }
        }
    }
}

/// Like [`without_secrets_in_output`], and also redacts header-form secrets
/// preceded by `/` in embedded filesystem paths (such as
/// `docs/Authorization: Basic ... is too large to diff.`).
pub fn without_secrets_in_output_with_path_headers(said: &str) -> String {
    let cleaned = without_secrets_in_output(said);
    redact_slash_separated_headers(&cleaned)
}

/// Redact header-form and assignment-form secrets inside `/`-separated path
/// components that prose redaction skipped because of the preceding `/`,
/// including values starting with or spanning across a `/` (such as base64
/// Basic credentials) and bare repeats across components.
fn redact_slash_separated_headers(cleaned: &str) -> String {
    redact_slash_separated_headers_collecting(cleaned).0
}

fn trailing_ascii_ident(s: &str, allow_underscore: bool) -> &str {
    let bytes = s.as_bytes();
    let mut start = bytes.len();
    while start > 0 {
        let b = bytes[start - 1];
        if b.is_ascii_alphanumeric() || b == b'-' || (allow_underscore && b == b'_') {
            start -= 1;
        } else {
            break;
        }
    }
    &s[start..]
}

fn has_dangling_secret_prefix(part: &str) -> bool {
    let trimmed = part.trim_end_matches([' ', '\t']);
    if let Some(before_delim) = trimmed.strip_suffix([':', '=']) {
        let key_part = before_delim.trim_end_matches([' ', '\t']);
        let key = trailing_ascii_ident(key_part, true);
        if !key.is_empty() && (is_secret_header_name(key) || is_secret_key_name(key)) {
            return true;
        }
    }
    if trimmed.len() < part.len() {
        let word = trailing_ascii_ident(trimmed, false);
        if AUTH_SCHEMES.iter().any(|scheme| word.eq_ignore_ascii_case(scheme)) {
            let word_start = trimmed.len() - word.len();
            let before_scheme = trimmed[..word_start].trim_end_matches([' ', '\t']);
            if let Some(before_delim) = before_scheme.strip_suffix([':', '=']) {
                let key_part = before_delim.trim_end_matches([' ', '\t']);
                let key = trailing_ascii_ident(key_part, true);
                if !key.is_empty() && is_auth_header(key) {
                    return true;
                }
            }
        }
    }
    false
}

/// Whether `part` is a scheme-less `user:pass@host` path component (such as
/// `alice:orchid-password=west@forge`), whose `@host` delimiter must stay
/// intact so segment-level sign-in redaction can hide the entire sign-in
/// (including the username and password prefix) rather than only a trailing
/// `password=...` substring.
fn looks_like_part_signin(part: &str) -> bool {
    let Some((creds, host)) = part.rsplit_once('@') else {
        return false;
    };
    let Some((user, _)) = creds.split_once(':') else {
        return false;
    };
    !host.is_empty()
        && !host.starts_with(char::is_whitespace)
        && !creds.contains(char::is_whitespace)
        && !creds.ends_with(':')
        && !is_secret_header_name(user)
}

fn redact_slash_separated_headers_collecting(cleaned: &str) -> (String, CollectedSecrets) {
    if !cleaned.contains('/') || !cleaned.contains([':', '=']) {
        return (cleaned.to_owned(), CollectedSecrets::default());
    }
    let mut out = String::with_capacity(cleaned.len());
    let mut collected = CollectedSecrets::default();
    let mut offset = 0usize;
    let mut first_part = true;
    loop {
        if !first_part {
            out.push('/');
        }
        first_part = false;
        let tail = &cleaned[offset..];
        let (part, has_more) = match tail.find('/') {
            Some(slash) => (&tail[..slash], true),
            None => (tail, false),
        };
        if !part.contains([':', '=']) || looks_like_part_signin(part) {
            out.push_str(part);
            if !has_more {
                break;
            }
            offset += part.len() + 1;
            continue;
        }
        let mut raw_spans_slash = false;
        if has_more {
            let mut seg_ranges = Vec::new();
            if part.contains(':') {
                find_secret_headers_and_json_fields(part, &mut seg_ranges);
            }
            if part.contains('=') {
                find_secret_assignments(part, &mut seg_ranges);
            }
            raw_spans_slash =
                seg_ranges.iter().any(|r| part[r.end..].bytes().all(|b| matches!(b, b' ' | b'\t')))
                    || has_dangling_secret_prefix(part);
        }
        if raw_spans_slash {
            let mut tail_ranges = Vec::new();
            if part.contains(':') {
                find_secret_headers_and_json_fields(tail, &mut tail_ranges);
            }
            if part.contains('=') {
                find_secret_assignments(tail, &mut tail_ranges);
            }
            if let Some(span_end) = tail_ranges
                .iter()
                .filter(|r| r.start <= part.len() && r.end > part.len())
                .map(|r| r.end)
                .max()
            {
                // Do not swallow a later `/`-component that begins its own
                // header or assignment (e.g. `.../Authorization=Basic ...`).
                let mut stop_at = None;
                let mut scan_pos = part.len() + 1;
                while scan_pos < span_end {
                    let next_slash = tail[scan_pos..span_end].find('/').map(|rel| scan_pos + rel);
                    let seg_end = next_slash.unwrap_or(span_end);
                    let seg = &tail[scan_pos..seg_end];
                    if let Some((lhs, _)) = seg.trim_end_matches('=').split_once([':', '=']) {
                        let key = trailing_ascii_ident(lhs.trim_end_matches([' ', '\t']), true);
                        if !key.is_empty()
                            && (is_secret_header_name(key) || is_secret_key_name(key))
                        {
                            stop_at = Some(scan_pos - 1);
                            break;
                        }
                    }
                    let Some(slash) = next_slash else { break };
                    scan_pos = slash + 1;
                }
                let consumed = match stop_at {
                    Some(cut) if cut > part.len() => cut,
                    Some(_) => 0,
                    None => tail[span_end..].find('/').map_or(tail.len(), |rel| span_end + rel),
                };
                if consumed > part.len() {
                    let chunk = &tail[..consumed];
                    let (_, part_secrets) = redact_non_address_secrets_split(part, false, &[]);
                    collected.merge_from(part_secrets);
                    let (hidden, chunk_secrets) =
                        redact_non_address_secrets_split(chunk, false, &[]);
                    collected.merge_from(chunk_secrets);
                    out.push_str(&hidden);
                    if consumed == tail.len() {
                        break;
                    }
                    offset += consumed + 1;
                    continue;
                }
            }
        }
        let (hidden, seg_secrets) = redact_non_address_secrets_split(part, false, &[]);
        collected.merge_from(seg_secrets);
        out.push_str(&hidden);
        if !has_more {
            break;
        }
        offset += part.len() + 1;
    }
    let extra = collected.as_extra_list();
    let final_out =
        if extra.is_empty() { out } else { redact_non_address_secrets(&out, false, &extra).0 };
    (final_out, collected)
}

fn without_secrets_in_path_surviving(path: &str) -> Vec<bool> {
    let written = without_secrets_whole_tracked(Tracked::new(path, 0));
    let plain = unescape_addresses_tracked(&written, false);
    let plain_text = plain.text.clone();
    let hidden = without_secrets_whole_tracked(plain);
    let read_first =
        without_secrets_whole_tracked(unescape_addresses_tracked(&Tracked::new(path, 0), false));
    let left = |s: &str| (s.chars().filter(|c| *c != '…').count(), s.chars().count());
    let best = if left(&read_first.text) < left(&hidden.text) { read_first } else { hidden };
    let chosen = if best.text == plain_text { written } else { best };
    let chosen = redact_json_escaped_addresses_tracked(chosen, true);
    let mut surviving = vec![false; path.len()];
    for orig in chosen.origin.into_iter().flatten() {
        surviving[orig] = true;
    }
    surviving
}

/// Clean a command line (`binary` and `args`) for an error message:
/// 1. Pair split credential flags (`--token` `value`, `curl -u` `user:pass`,
///    `docker login -p` `pw`, `:_authToken` `value`, `Bearer` `value`) and scan
///    each argument independently for non-address secrets, then redact bare
///    copies of any discovered secret across all arguments. Running per
///    argument keeps headers, multiline quotes, and wrapped `Bearer` scans
///    from bleeding across argument boundaries.
/// 2. Redact addresses inside each argument independently as a standalone
///    path (so an address in one argument never swallows `@` in a later
///    argument such as `jj -r @-`), then finish per-argument non-address
///    redaction.
fn is_wrapper_duration(arg: &str) -> bool {
    let trimmed = arg.strip_suffix(['s', 'm', 'h', 'd']).unwrap_or(arg);
    !trimmed.is_empty()
        && !trimmed.starts_with(['+', '-'])
        && trimmed.bytes().any(|b| b.is_ascii_digit())
        && trimmed.parse::<f64>().is_ok_and(|n| n.is_finite() && n >= 0.0)
}

fn is_env_assignment_arg(arg: &str) -> bool {
    arg.split_once('=').is_some_and(|(k, _)| {
        !k.is_empty()
            && (k.as_bytes()[0].is_ascii_alphabetic() || k.as_bytes()[0] == b'_')
            && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

fn wrapper_option_takes_value(wrapper: &str, arg: &str) -> bool {
    match wrapper {
        "env" => matches!(arg, "-u" | "-C" | "--unset" | "--chdir"),
        "sudo" => matches!(
            arg,
            "-u" | "-g"
                | "-h"
                | "-p"
                | "-C"
                | "-D"
                | "-R"
                | "-T"
                | "-U"
                | "-r"
                | "-t"
                | "--user"
                | "--group"
                | "--host"
                | "--prompt"
                | "--chdir"
                | "--close-from"
                | "--other-user"
                | "--role"
                | "--type"
                | "--command-timeout"
        ),
        "timeout" => matches!(arg, "-k" | "-s" | "--kill-after" | "--signal"),
        "nice" => matches!(arg, "-n" | "--adjustment"),
        "stdbuf" => matches!(arg, "-i" | "-o" | "-e" | "--input" | "--output" | "--error"),
        "ionice" => matches!(arg, "-c" | "-n" | "--class" | "--classdata"),
        "xargs" => matches!(
            arg,
            "-n" | "-L"
                | "-P"
                | "-I"
                | "-J"
                | "-R"
                | "-S"
                | "-E"
                | "-d"
                | "-s"
                | "-a"
                | "--max-args"
                | "--max-chars"
                | "--max-lines"
                | "--max-procs"
                | "--delimiter"
                | "--arg-file"
        ),
        "exec" => arg == "-a",
        _ => false,
    }
}

/// Find the index in `parts` of the effective executable after any leading
/// command wrappers (`env`, `sudo`, `timeout`, `command`, `exec`, `time`,
/// `nohup`, `nice`, `stdbuf`, `ionice`, `xargs`), their options, and inline
/// `KEY=VALUE` assignments.
fn effective_command_index(parts: &[&str]) -> usize {
    let mut idx = 0;
    while idx < parts.len() {
        let base = parts[idx].rsplit(['/', '\\']).next().unwrap_or(parts[idx]);
        if idx > 0 && is_env_assignment_arg(parts[idx]) {
            idx += 1;
            continue;
        }
        let wrapper = base.to_ascii_lowercase();
        let is_wrapper = matches!(
            wrapper.as_str(),
            "env"
                | "command"
                | "exec"
                | "time"
                | "nohup"
                | "nice"
                | "sudo"
                | "timeout"
                | "stdbuf"
                | "ionice"
                | "xargs"
        );
        if !is_wrapper {
            break;
        }
        idx += 1;
        let mut consumed_timeout_duration = false;
        while idx < parts.len() {
            let arg = parts[idx];
            if arg == "--" {
                idx += 1;
                break;
            }
            if wrapper_option_takes_value(&wrapper, arg) {
                idx = (idx + 2).min(parts.len());
                continue;
            }
            if wrapper == "timeout" && !consumed_timeout_duration && is_wrapper_duration(arg) {
                consumed_timeout_duration = true;
                idx += 1;
                continue;
            }
            if arg.starts_with('-')
                || (matches!(wrapper.as_str(), "env" | "sudo") && is_env_assignment_arg(arg))
            {
                idx += 1;
                continue;
            }
            break;
        }
    }
    idx.min(parts.len().saturating_sub(1))
}

pub fn without_secrets_in_command(binary: &str, args: &[&str]) -> String {
    let mut parts = Vec::with_capacity(1 + args.len());
    parts.push(binary);
    parts.extend_from_slice(args);

    let cmd_idx = effective_command_index(&parts);
    let bin_name = parts[cmd_idx].rsplit(['/', '\\']).next().unwrap_or(parts[cmd_idx]);
    let is_curl = bin_name.eq_ignore_ascii_case("curl");
    let is_login_cli = matches!(
        bin_name.to_ascii_lowercase().as_str(),
        "docker" | "podman" | "helm" | "oras" | "skopeo" | "gh"
    );
    let mut saw_login = false;
    let mut per_part_ranges: Vec<Vec<Range<usize>>> = vec![Vec::new(); parts.len()];
    let mut all_extracted: Vec<String> = Vec::new();
    let mut deferred_extracted: Vec<String> = Vec::new();
    let mut exact_arg_secrets: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut seen_extracted: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut push_into = |track_dst: &mut Vec<String>, val: &str| {
        if !val.is_empty()
            && !val.starts_with('-')
            && !is_benign_value(val)
            && !is_bare_address_prefix(val)
        {
            exact_arg_secrets.insert(val.to_owned());
        }
        if is_trackable_secret_value(val) && seen_extracted.insert(val.to_owned()) {
            track_dst.push(val.to_owned());
        }
    };

    for i in 1..parts.len() {
        let arg = parts[i];
        let in_effective_cmd = i > cmd_idx;
        if in_effective_cmd && arg == "login" {
            saw_login = true;
        }
        let mut curl_expects_next_user = false;
        if is_curl
            && in_effective_cmd
            && arg.len() > "--user=".len()
            && arg
                .as_bytes()
                .get(.."--user=".len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"--user="))
        {
            let attached = &arg["--user=".len()..];
            if !is_angle_placeholder(attached)
                && !is_benign_value(attached)
                && !is_shell_var_reference("--user", attached)
            {
                per_part_ranges[i].push("--user=".len()..arg.len());
                push_into(&mut all_extracted, attached);
                if let Some((_user, pass)) = attached.split_once(':')
                    && !pass.is_empty()
                {
                    push_into(&mut all_extracted, pass);
                }
            }
            continue;
        }
        if is_curl
            && in_effective_cmd
            && let Some((val_offset, attached)) = curl_short_user_flag(arg)
        {
            if !attached.is_empty() {
                if !is_angle_placeholder(attached)
                    && !is_benign_value(attached)
                    && !is_shell_var_reference("-u", attached)
                {
                    per_part_ranges[i].push(val_offset..arg.len());
                    push_into(&mut all_extracted, attached);
                    if let Some((_user, pass)) = attached.split_once(':')
                        && !pass.is_empty()
                    {
                        push_into(&mut all_extracted, pass);
                    }
                }
                continue;
            }
            curl_expects_next_user = true;
        }
        let Some(&next) = parts.get(i + 1) else { continue };
        let is_curl_user_flag = curl_expects_next_user
            || (is_curl && in_effective_cmd && arg.eq_ignore_ascii_case("--user"));
        let expects_secret = if arg.eq_ignore_ascii_case("bearer") {
            !is_bearer_prose_word(next)
        } else if is_curl_user_flag {
            true
        } else if !arg.contains('=') {
            if let Some(flag) = arg.strip_prefix("--") {
                is_secret_key_name(flag)
            } else {
                (is_login_cli && in_effective_cmd && saw_login && arg == "-p")
                    || arg.ends_with(":_authToken")
                    || arg.ends_with(":_auth")
                    || arg.ends_with(":_password")
            }
        } else {
            false
        };
        let next_valid = if is_curl_user_flag {
            is_curl_user_value_candidate(next)
        } else {
            !next.is_empty() && !next.starts_with(['-', '<', '['])
        };
        if expects_secret
            && next_valid
            && !is_benign_value(next)
            && !is_shell_var_reference(arg, next)
            && !is_cli_flag_prose_word(next)
        {
            per_part_ranges[i + 1].push(0..next.len());
            push_into(&mut all_extracted, next);
            if is_curl_user_flag
                && let Some((_user, pass)) = next.split_once(':')
                && !pass.is_empty()
            {
                push_into(&mut all_extracted, pass);
            }
        }
    }

    for (idx, part) in parts.iter().enumerate() {
        let (ranges, values) = find_non_address_secret_ranges_with_values(part, true, &[]);
        per_part_ranges[idx].extend(ranges);
        for val in values.extracted.into_iter().chain(values.exact) {
            push_into(&mut all_extracted, &val);
        }
        for val in values.deferred.into_iter().chain(values.deferred_exact) {
            push_into(&mut deferred_extracted, &val);
        }
        let mut url_secrets = CollectedSecrets::default();
        collect_url_signin_passwords(part, &mut url_secrets);
        for val in url_secrets.as_extra_list() {
            push_into(&mut all_extracted, &val);
        }
        if idx > 0 && part.contains('/') && part.contains([':', '=']) {
            let (_, slash_secrets) = redact_slash_separated_headers_collecting(part);
            for val in slash_secrets.as_extra_list() {
                push_into(&mut deferred_extracted, &val);
            }
        }
    }
    all_extracted.extend(deferred_extracted);

    let matcher = SecretMatcher::new(all_extracted.iter().map(String::as_str));
    let mut cleaned = String::with_capacity(parts.iter().map(|p| p.len() + 1).sum::<usize>());
    for (idx, part) in parts.iter().enumerate() {
        if idx > 0 {
            cleaned.push(' ');
        }
        let ranges = &mut per_part_ranges[idx];
        if idx > 0 && exact_arg_secrets.contains(*part) {
            ranges.push(0..part.len());
        }
        if !matcher.is_empty() {
            let part_views = build_views(part);
            matcher.push_matches(part, &part_views, true, ranges);
        }
        ranges.sort_by_key(|r| (r.start, r.end));
        let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
        for range in ranges.iter().cloned() {
            match merged.last_mut() {
                Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
                _ => merged.push(range),
            }
        }
        let redacted = if merged.is_empty() {
            (*part).to_owned()
        } else {
            let mut out = String::with_capacity(part.len());
            let mut at = 0;
            for range in merged {
                out.push_str(&part[at..range.start]);
                out.push('…');
                at = range.end;
            }
            out.push_str(&part[at..]);
            out
        };
        let path_clean = without_secrets_in_path(&redacted);
        let path_clean =
            if idx > 0 { redact_slash_separated_headers(&path_clean) } else { path_clean };
        let part_clean = redact_non_address_secrets(&path_clean, false, &all_extracted).0;
        cleaned.push_str(&part_clean);
    }
    cleaned
}

/// Redact address secrets (sign-ins, queries, fragments, token-like path
/// segments) concealed by JSON Unicode escapes such as `\u003a`, `\u002f`,
/// `\u0040`, `\u003f`, or `\u0023`, mapping only the replaced spans back onto
/// the original text so unrelated escapes and JSON syntax stay intact.
fn redact_json_escaped_addresses_tracked(src: Tracked, whole: bool) -> Tracked {
    if !src.text.contains("\\u") {
        return src;
    }
    let mut views: Vec<TextView<'_>> = Vec::new();
    // Address-syntax-only JSON views keep `\u0022`, `\u003c`, and `\u003e`
    // encoded so prose delimiters inside queries (`?q=x\u003ey&sig=...`,
    // `?q={\u0022id\u0022:1}`) cannot truncate query redaction early.
    let mut prev_idx: Option<usize> = None;
    for _ in 0..JSON_DECODE_LEVELS {
        let decoded = match prev_idx {
            None => TextView::Raw(&src.text).json_address_decoded(),
            Some(i) => views[i].json_address_decoded(),
        };
        let Some(decoded) = decoded else { break };
        views.push(decoded);
        prev_idx = Some(views.len() - 1);
    }
    // Full JSON views catch arbitrary `\uXXXX` escapes (e.g. inside schemes or
    // embedded control characters). When an intermediate decode matches an
    // address-only view, continue full decoding from that view rather than
    // stopping early.
    prev_idx = None;
    for _ in 0..JSON_DECODE_LEVELS {
        let decoded = match prev_idx {
            None => TextView::Raw(&src.text).json_decoded(),
            Some(i) => views[i].json_decoded(),
        };
        let Some(decoded) = decoded else { break };
        if let Some(existing_idx) =
            views.iter().position(|existing| existing.text() == decoded.text())
        {
            prev_idx = Some(existing_idx);
        } else {
            views.push(decoded);
            prev_idx = Some(views.len() - 1);
        }
    }
    let json_count = views.len();
    for i in 0..json_count {
        if has_escapes_or_controls(views[i].text())
            && let Some(stripped) = views[i].map_with(sanitize_next)
            && !views.iter().any(|existing| existing.text() == stripped.text())
        {
            views.push(stripped);
        }
    }
    let mut ranges: Vec<Range<usize>> = Vec::new();
    for view in &views {
        let decoded = view.text();
        let redacted = if whole {
            without_secrets_whole_tracked(Tracked::new(decoded, 0))
        } else {
            without_address_secrets_tracked(Tracked::new(decoded, 0))
        };
        let mut surviving = vec![false; decoded.len()];
        for orig in redacted.origin.into_iter().flatten() {
            surviving[orig] = true;
        }
        let mut at = 0;
        while at < surviving.len() {
            if surviving[at] {
                at += 1;
                continue;
            }
            let start = at;
            while at < surviving.len() && !surviving[at] {
                at += 1;
            }
            let orig = view.origin_for_secret(start..at, &src.text);
            if !orig.is_empty() && &src.text[orig.clone()] != "…" {
                ranges.push(orig);
            }
        }
    }
    if ranges.is_empty() {
        return src;
    }
    ranges.sort_by_key(|r| (r.start, r.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    let mut dst = Tracked::with_capacity(src.text.len());
    let mut at = 0;
    for range in merged {
        dst.push_slice(&src, at..range.start);
        dst.push_ellipsis();
        at = range.end;
    }
    dst.push_slice(&src, at..src.text.len());
    dst
}

/// [`without_secrets`], for a standalone path or name that can be anything:
/// addresses in it do not end at spaces, quotes, angle brackets, backticks or
/// line breaks, and JSON escapes (`\/`, `\u002f`, `\u003a`, `\u0040`,
/// `\u003f`, `\u0023`, ...) are read where that hides more. One with nothing to
/// hide stays as it was written.
pub fn without_secrets_in_path(path: &str) -> String {
    let hidden = hide_with_unescaped(path, false, without_secrets_whole);
    redact_json_escaped_addresses_tracked(Tracked::new(&hidden, 0), true).text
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
fn starts_with_single_label_host(token: &str) -> bool {
    let end = token.find(['/', '?', '#']).unwrap_or(token.len());
    let mut authority = &token[..end];
    while let Some(last) = authority.chars().next_back() {
        if matches!(last, ',' | ';' | ')' | '}' | ']' | '\'' | '"' | '`' | '>' | '.') {
            authority = &authority[..authority.len() - last.len_utf8()];
        } else {
            break;
        }
    }
    let host = match authority.rsplit_once(':') {
        Some((h, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => authority,
    };
    !host.is_empty()
        && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && host.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && host.as_bytes().last().is_some_and(u8::is_ascii_alphanumeric)
}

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
            '\\' => {
                (i == 0 || token.as_bytes()[i - 1] != b'\\')
                    && escaped_closes_address(&token[i..end])
            }
            '\x1b' => strip_leading_sgr(&token[i..end])
                .is_some_and(|after| !after.starts_with(char::is_alphanumeric)),
            _ => false,
        };
        if closes_address {
            end = i;
            break;
        }
    }
    fn strip_trailing_punct(mut s: &str) -> &str {
        while let Some(last) = s.chars().next_back() {
            let strip = matches!(last, ',' | ';' | ')' | '}')
                || (last == ']' && !s.starts_with('['))
                || (last == '.' && !s.ends_with(".."));
            if !strip {
                break;
            }
            s = &s[..s.len() - last.len_utf8()];
        }
        s
    }
    let authority = strip_trailing_punct(&token[..end]);
    let trimmed = trim_trailing_escaped_apostrophe(authority);
    let authority = if trimmed < authority.len() {
        strip_trailing_punct(&authority[..trimmed])
    } else {
        authority
    };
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

/// How many times over JSON escaping is decoded when looking for non-address
/// secrets (`{"a":"{\"Authorization\":\"Bearer ...\"}"}`).
const JSON_DECODE_LEVELS: usize = 3;

/// A view of the original text, either as-is or decoded/escape-stripped with a
/// byte-exact mapping back to the original byte offsets.
enum TextView<'a> {
    Raw(&'a str),
    Mapped { text: String, starts: Vec<usize>, ends: Vec<usize> },
}

impl<'a> TextView<'a> {
    fn text(&self) -> &str {
        match self {
            TextView::Raw(s) => s,
            TextView::Mapped { text, .. } => text,
        }
    }

    fn origin_for_secret(&self, range: Range<usize>, raw: &str) -> Range<usize> {
        if range.is_empty() {
            return 0..0;
        }
        match self {
            TextView::Raw(_) => range,
            TextView::Mapped { starts, ends, .. } => {
                let mut orig_start = starts[range.start];
                let orig_end = ends[range.end - 1];
                // If non-SGR escape bytes (such as a malformed CSI `\x1b[d`
                // that consumed the secret's first character) sit between the
                // previous kept character and `orig_start`, cover them too so
                // the consumed byte cannot leak in raw/escaped output. Preserve
                // valid leading SGR color codes (`\x1b[0-9;]*m`).
                let prev_end = if range.start > 0 { ends[range.start - 1] } else { 0 };
                if prev_end < orig_start {
                    let mut gap = &raw[prev_end..orig_start];
                    let mut after_sgr = prev_end;
                    while let Some(rest) = strip_leading_sgr(gap) {
                        after_sgr += gap.len() - rest.len();
                        gap = rest;
                    }
                    if !gap.is_empty() {
                        orig_start = after_sgr;
                    }
                }
                orig_start..orig_end
            }
        }
    }

    fn byte_span(&self, at: usize, len: usize) -> (usize, usize) {
        match self {
            TextView::Raw(_) => (at, at + len),
            TextView::Mapped { starts, ends, .. } => (starts[at], ends[at + len - 1]),
        }
    }

    fn map_with(&self, next: fn(&str) -> (usize, Option<char>)) -> Option<TextView<'static>> {
        let src = self.text();
        let mut text = String::with_capacity(src.len());
        let mut starts = Vec::with_capacity(src.len());
        let mut ends = Vec::with_capacity(src.len());
        let mut at = 0;
        let mut changed = false;
        while at < src.len() {
            let first = src[at..].chars().next()?;
            let (raw_len, kept) = next(&src[at..]);
            let len = if raw_len == 0 { first.len_utf8() } else { raw_len };
            if kept != Some(first) || len != first.len_utf8() {
                changed = true;
            }
            if let Some(c) = kept {
                let (orig_start, orig_end) = self.byte_span(at, len);
                text.push(c);
                let clen = c.len_utf8();
                starts.resize(starts.len() + clen, orig_start);
                ends.resize(ends.len() + clen, orig_end);
            }
            at += len;
        }
        changed.then_some(TextView::Mapped { text, starts, ends })
    }

    fn json_decoded(&self) -> Option<TextView<'static>> {
        self.json_decoded_with(json_escape)
    }

    fn json_address_decoded(&self) -> Option<TextView<'static>> {
        self.json_decoded_with(json_address_escape)
    }

    fn json_decoded_with(
        &self,
        decode: fn(&str) -> Option<(char, usize)>,
    ) -> Option<TextView<'static>> {
        let src = self.text();
        if !src.contains('\\') {
            return None;
        }
        let mut text = String::with_capacity(src.len());
        let mut starts = Vec::with_capacity(src.len());
        let mut ends = Vec::with_capacity(src.len());
        let mut at = 0;
        let mut changed = false;
        while let Some(first) = src[at..].chars().next() {
            let (c, len) = match decode(&src[at..]) {
                Some((decoded, len)) => {
                    changed = true;
                    (decoded, len)
                }
                None => (first, first.len_utf8()),
            };
            let (orig_start, orig_end) = self.byte_span(at, len);
            text.push(c);
            let clen = c.len_utf8();
            starts.resize(starts.len() + clen, orig_start);
            ends.resize(ends.len() + clen, orig_end);
            at += len;
        }
        changed.then_some(TextView::Mapped { text, starts, ends })
    }
}

/// Like [`json_escape`], but decodes only `\\`, `\/`, and the JSON Unicode
/// escapes for address punctuation (`\u0023` `#`, `\u0026` `&`, `\u002f` `/`,
/// `\u003a` `:`, `\u003f` `?`, `\u0040` `@`), leaving `\u0022`, `\u003c`, and
/// `\u003e` encoded so prose terminators inside queries cannot truncate query
/// redaction early.
fn json_address_escape(text: &str) -> Option<(char, usize)> {
    let rest = text.strip_prefix('\\')?;
    match rest.chars().next()? {
        c @ ('\\' | '/') => Some((c, 2)),
        'u' => {
            let hex = rest.get(1..5)?;
            if hex.len() == 4 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                let ch = match u16::from_str_radix(hex, 16).ok()? {
                    0x0023 => '#',
                    0x0026 => '&',
                    0x002f => '/',
                    0x003a => ':',
                    0x003f => '?',
                    0x0040 => '@',
                    _ => return None,
                };
                return Some((ch, 6));
            }
            None
        }
        _ => None,
    }
}

/// `\n`, `\"`, `\/`, `\u001b` and others, as in a JSON string.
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
            let unit = |s: &str| {
                let digits = s.strip_prefix("\\u")?.get(..4)?;
                digits
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit())
                    .then(|| u16::from_str_radix(digits, 16).ok())?
            };
            let first = unit(text)?;
            let units = [first, unit(&text[6..]).unwrap_or(0)];
            let c = char::decode_utf16(units).next()?.ok()?;
            return Some((c, 6 * c.len_utf16()));
        }
        _ => return None,
    };
    Some((c, 2))
}

/// Local terminal escape strippers matching Tempest's terminal/prompt/one-line
/// sanitizers without importing from higher architectural layers (`arch-core`
/// allows no crate-internal dependencies).
fn strip_next(text: &str) -> (usize, Option<char>) {
    let mut chars = text.chars();
    let kind = match chars.next() {
        Some('\x1b') => chars.next(),
        Some('\u{90}') => Some('P'),
        Some('\u{98}') => Some('X'),
        Some('\u{9b}') => Some('['),
        Some('\u{9d}') => Some(']'),
        Some('\u{9e}') => Some('^'),
        Some('\u{9f}') => Some('_'),
        c => {
            let kept = c.filter(|c| matches!(c, '\n' | '\t') || !c.is_control());
            return (c.map_or(0, char::len_utf8), kept);
        }
    };
    match kind {
        Some('[') => {
            chars.find(|c| matches!(c, '@'..='~' | '\x18' | '\x1a'));
        }
        Some(']' | 'P' | '_' | '^' | 'X') => {
            while let Some(c) = chars.next() {
                if matches!(c, '\x07' | '\u{9c}' | '\x18' | '\x1a') {
                    break;
                }
                if c == '\x1b' && chars.as_str().starts_with('\\') {
                    chars.next();
                    break;
                }
            }
        }
        _ => {}
    }
    (text.len() - chars.as_str().len(), None)
}

fn sanitize_next(text: &str) -> (usize, Option<char>) {
    let mut chars = text.chars();
    let kind = match chars.next() {
        Some('\x1b') => {
            let c = chars.clone().next().filter(|c| (' '..='~').contains(c));
            c.and_then(|_| chars.next())
        }
        Some('\u{90}') => Some('P'),
        Some('\u{98}') => Some('X'),
        Some('\u{9b}') => Some('['),
        Some('\u{9d}') => Some(']'),
        Some('\u{9e}') => Some('^'),
        Some('\u{9f}') => Some('_'),
        Some('\r') => return (if chars.as_str().starts_with('\n') { 2 } else { 1 }, Some('\n')),
        c => {
            let kept = c.filter(|c| matches!(c, '\n' | '\t') || !c.is_control());
            return (c.map_or(0, char::len_utf8), kept);
        }
    };
    match kind {
        Some('[') => {
            chars.find(|c| matches!(c, '@'..='~' | '\x18' | '\x1a'));
        }
        Some(']') => {
            let end = chars.find(|c| matches!(c, '\x07' | '\u{9c}' | '\x18' | '\x1a' | '\x1b'));
            if end == Some('\x1b') && chars.as_str().starts_with('\\') {
                chars.next();
            }
        }
        Some('P' | 'X' | '^' | '_') => {
            while let Some(c) = chars.next() {
                if matches!(c, '\u{9c}' | '\x18' | '\x1a') {
                    break;
                }
                if c == '\x1b' && chars.as_str().starts_with('\\') {
                    chars.next();
                    break;
                }
            }
        }
        Some(' '..='/') => {
            let end = chars.as_str().trim_start_matches(|c| (' '..='/').contains(&c));
            chars = end.strip_prefix(|c| ('0'..='~').contains(&c)).unwrap_or(end).chars();
        }
        _ => {}
    }
    (text.len() - chars.as_str().len(), None)
}

fn one_line_next(text: &str) -> (usize, Option<char>) {
    const OTHER_BREAKS: [char; 5] = ['\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}'];
    let break_len = |s: &str| match s.chars().next() {
        Some('\x1b') if s.starts_with("\x1bE") => 2,
        Some(c) if c == '\n' || OTHER_BREAKS.contains(&c) => c.len_utf8(),
        _ => 0,
    };
    let cr = usize::from(text.starts_with('\r'));
    match cr + break_len(&text[cr..]) {
        0 => sanitize_next(text),
        len => (len, Some('\n')),
    }
}

fn strip_terminal_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        let (raw_len, kept) = strip_next(rest);
        out.extend(kept);
        let len =
            if raw_len == 0 { rest.chars().next().map_or(1, char::len_utf8) } else { raw_len };
        rest = &rest[len..];
    }
    out
}

fn strip_preserving_cr_next(rest: &str) -> (usize, Option<char>) {
    if rest.starts_with('\r') {
        if rest.starts_with("\r\n") { (2, Some('\n')) } else { (1, Some('\r')) }
    } else {
        sanitize_next(rest)
    }
}

fn has_escapes_or_controls(text: &str) -> bool {
    text.chars().any(|c| {
        !matches!(c, '\n' | '\t') && (c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    })
}

fn build_views(text: &str) -> Vec<TextView<'_>> {
    let mut views = vec![TextView::Raw(text)];
    // Decode nested JSON strings (up to JSON_DECODE_LEVELS).
    let mut last = 0;
    for _ in 0..JSON_DECODE_LEVELS {
        let Some(decoded) = views[last].json_decoded() else { break };
        views.push(decoded);
        last = views.len() - 1;
    }
    // Strip terminal escapes/controls under each sanitizer used across Tempest.
    let base_count = views.len();
    for i in 0..base_count {
        if !has_escapes_or_controls(views[i].text()) {
            continue;
        }
        for reader in
            [strip_next as fn(&str) -> (usize, Option<char>), sanitize_next, one_line_next]
        {
            if let Some(stripped) = views[i].map_with(reader)
                && !views.iter().any(|existing| existing.text() == stripped.text())
            {
                views.push(stripped);
            }
        }
    }
    views
}

/// Find merged non-address secret byte ranges across `text`, alongside the
/// concrete non-deferred secret values extracted in this pass (so a subsequent
/// pass after address redaction can still mask bare repeats that overlapped an
/// address prefix). When `skip_unclosed_address` is true, secrets sitting
/// inside an unclosed address on the same line (such as
/// `https://user:token=foo@host` or `https://a.test/?access_token=s3cret`) are
/// deferred so address redaction handles the whole address first.
#[derive(Default)]
struct ExtractedSecretValues {
    extracted: Vec<String>,
    deferred: Vec<String>,
    exact: Vec<String>,
    deferred_exact: Vec<String>,
}

fn find_non_address_secret_ranges(
    text: &str,
    skip_unclosed_address: bool,
    extra_values: &[String],
) -> (Vec<Range<usize>>, Vec<String>) {
    let (ranges, mut values) =
        find_non_address_secret_ranges_with_values(text, skip_unclosed_address, extra_values);
    values.extracted.extend(values.deferred);
    (ranges, values.extracted)
}

/// Linear-time matcher for bare repeats of collected secret values across
/// views, using Aho-Corasick overlapping search so matching stays `O(N)` even
/// when hundreds of distinct credentials share a prefix.
struct SecretMatcher<'a> {
    secrets: Vec<&'a str>,
    is_short: Vec<bool>,
    ac: Option<aho_corasick::AhoCorasick>,
}

impl<'a> SecretMatcher<'a> {
    fn new(secrets: impl IntoIterator<Item = &'a str>) -> Self {
        let secrets: Vec<&'a str> = secrets.into_iter().filter(|s| !s.is_empty()).collect();
        let is_short: Vec<bool> = secrets.iter().map(|s| s.chars().count() < 8).collect();
        let ac =
            if secrets.is_empty() { None } else { aho_corasick::AhoCorasick::new(&secrets).ok() };
        Self { secrets, is_short, ac }
    }

    fn is_empty(&self) -> bool {
        self.secrets.is_empty()
    }

    fn push_matches(
        &self,
        text: &str,
        views: &[TextView<'_>],
        skip_unclosed_address: bool,
        out: &mut Vec<Range<usize>>,
    ) {
        if self.secrets.is_empty() {
            return;
        }
        for view in views {
            let s = view.text();
            let mut record = |idx: usize, hit_start: usize, hit_end: usize| {
                if self.is_short[idx] {
                    let prev_word = hit_start
                        .checked_sub(1)
                        .is_some_and(|i| s.as_bytes()[i].is_ascii_alphanumeric());
                    let next_word =
                        s.as_bytes().get(hit_end).is_some_and(u8::is_ascii_alphanumeric);
                    if prev_word || next_word {
                        return;
                    }
                }
                let orig = view.origin_for_secret(hit_start..hit_end, text);
                if orig.is_empty() {
                    return;
                }
                if skip_unclosed_address
                    && (in_unclosed_address(text, orig.start)
                        || overlaps_address_prefix(text, orig.clone())
                        || (!matches!(view, TextView::Raw(_))
                            && (in_unclosed_address(s, hit_start)
                                || overlaps_address_prefix(s, hit_start..hit_end))))
                {
                    return;
                }
                out.push(orig);
            };
            if let Some(ref ac) = self.ac {
                for m in ac.find_overlapping_iter(s) {
                    record(m.pattern().as_usize(), m.start(), m.end());
                }
            } else {
                for (idx, &secret) in self.secrets.iter().enumerate() {
                    for (hit_start, _) in s.match_indices(secret) {
                        record(idx, hit_start, hit_start + secret.len());
                    }
                }
            }
        }
    }
}

fn find_non_address_secret_ranges_with_values(
    text: &str,
    skip_unclosed_address: bool,
    extra_values: &[String],
) -> (Vec<Range<usize>>, ExtractedSecretValues) {
    if text.is_empty() {
        return (Vec::new(), ExtractedSecretValues::default());
    }
    let views = build_views(text);
    let mut found: Vec<Range<usize>> = Vec::new();
    let mut local: Vec<Range<usize>> = Vec::new();
    let mut extracted_values: Vec<String> = Vec::new();
    let mut deferred_values: Vec<String> = Vec::new();
    let mut exact_values: Vec<String> = Vec::new();
    let mut deferred_exact: Vec<String> = Vec::new();
    let mut seen_exact: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut seen_values: std::collections::HashSet<String> = extra_values.iter().cloned().collect();
    for view in &views {
        local.clear();
        let s = view.text();
        find_pem_private_keys(s, &mut local);
        let pem_end = local.len();
        find_secret_headers_and_json_fields(s, &mut local);
        let headers_end = local.len();
        find_bearer_tokens(s, &mut local);
        find_secret_assignments(s, &mut local);
        find_cli_flag_secrets(s, &mut local);
        let curl_start = local.len();
        find_curl_user_secrets(s, &mut local);
        let curl_end = local.len();
        find_known_tokens(s, &mut local);
        let mut register_candidate = |candidate: &str, deferred: bool| {
            if !candidate.is_empty()
                && candidate.len() <= 4096
                && !candidate.contains(['\n', '\r', '…'])
                && !is_benign_value(candidate)
                && !is_bare_address_prefix(candidate)
                && !looks_like_plain_english_prose(candidate.trim())
                && seen_exact.insert(candidate.to_owned())
            {
                if deferred {
                    deferred_exact.push(candidate.to_owned());
                } else {
                    exact_values.push(candidate.to_owned());
                }
            }
            if is_trackable_secret_value(candidate) && seen_values.insert(candidate.to_owned()) {
                if deferred {
                    deferred_values.push(candidate.to_owned());
                } else {
                    extracted_values.push(candidate.to_owned());
                }
            }
        };
        for (idx, range) in local.drain(..).enumerate() {
            if range.is_empty() {
                continue;
            }
            let orig = view.origin_for_secret(range.clone(), text);
            if orig.is_empty() {
                continue;
            }
            // In the raw view, ignore matches that contain only terminal
            // escape sequences (for example `NPM_TOKEN=\x1b[0m` or
            // `Bearer \x1b[1m"..."`), leaving actual tokens to the stripped view.
            if matches!(view, TextView::Raw(_))
                && has_escapes_or_controls(&text[orig.clone()])
                && strip_terminal_escapes(&text[orig.clone()]).trim().is_empty()
            {
                continue;
            }
            let deferred = skip_unclosed_address && in_unclosed_address(text, orig.start);
            // Track concrete non-PEM secret values found in this trace so a
            // later bare copy (e.g. `+ PASSWORD=demo-pass\n+ auth demo-pass`,
            // or a query token repeated bare on another line) is redacted too.
            // Keep deferred address values in their own budget so many query
            // parameters cannot displace an ordinary password assignment.
            if idx >= pem_end {
                let candidate = &s[range.clone()];
                register_candidate(candidate, deferred);
                // For YAML quoted scalars (`'team''privatepart'`,
                // `"blue\x41orchid"`, multiline `'orchid7\n  privatepart'`,
                // including after an auth scheme like `'Authorization': "Basic abcd\x41orchid"`),
                // also track the YAML-decoded / folded spelling so bare repeats
                // match the parsed value too.
                if (pem_end..headers_end).contains(&idx)
                    && let Some(&closing_q @ (b'\'' | b'"')) = s.as_bytes().get(range.end)
                {
                    if closing_q == b'\'' && candidate.contains("''") {
                        let unescaped = candidate.replace("''", "'");
                        if !unescaped.is_empty() && unescaped != candidate {
                            register_candidate(&unescaped, deferred);
                        }
                    }
                    if closing_q == b'"' && candidate.contains("\\x") {
                        let decoded = decode_yaml_hex_escapes(candidate);
                        if !decoded.is_empty() && decoded != candidate {
                            register_candidate(&decoded, deferred);
                        }
                    }
                    if candidate.contains(['\n', '\r'])
                        && let Some(folded) = fold_yaml_multiline_scalar(candidate, closing_q)
                        && !folded.is_empty()
                        && folded != candidate
                    {
                        register_candidate(&folded, deferred);
                    }
                }
                // For `curl -u user:pass`, also track the password portion by
                // itself (plus its shell-unescaped spelling when quoted or
                // backslash-escaped) so a bare repeat of the password on
                // another line or sibling field is redacted too.
                if (curl_start..curl_end).contains(&idx)
                    && let Some((_user, pass)) = candidate.split_once(':')
                    && !pass.is_empty()
                {
                    register_candidate(pass, deferred);
                    if pass.contains(['\\', '\'', '"']) {
                        let decoded = unescape_shell_word(pass);
                        if !decoded.is_empty() && decoded != pass {
                            register_candidate(&decoded, deferred);
                        }
                    }
                }
            }
            if deferred {
                continue;
            }
            found.push(orig);
        }
    }
    // Redact later bare (or JSON/ANSI-escaped) occurrences of secrets already
    // identified in this text.
    if !extracted_values.is_empty() || !deferred_values.is_empty() || !extra_values.is_empty() {
        let matcher = SecretMatcher::new(
            extracted_values.iter().chain(&deferred_values).chain(extra_values).map(String::as_str),
        );
        matcher.push_matches(text, &views, skip_unclosed_address, &mut found);
    }
    let values = ExtractedSecretValues {
        extracted: extracted_values,
        deferred: deferred_values,
        exact: exact_values,
        deferred_exact,
    };
    if found.is_empty() {
        return (found, values);
    }
    found.sort_by_key(|r| (r.start, r.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(found.len());
    for range in found {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    (merged, values)
}

/// Whether `val` is purely a bare address scheme prefix (`https://`, `https:/`,
/// `ssh://`, etc.) with nothing before the scheme or after the slashes, which
/// should never be tracked as a bare-copy secret value.
fn is_bare_address_prefix(val: &str) -> bool {
    let trimmed = val.trim();
    address_starts(trimmed).next().is_some_and(|start| {
        !start.scheme.is_empty()
            && start.colon == start.scheme.len()
            && start.after == trimmed.len()
    })
}

/// Whether an extracted secret value is specific enough to safely redact bare
/// repeats elsewhere in the same trace without clobbering ordinary prose.
fn is_trackable_secret_value(val: &str) -> bool {
    if val.len() > 4096 || val.contains(['\n', '\r', '…']) || is_benign_value(val) {
        return false;
    }
    let trimmed = val.trim();
    if trimmed != val || is_bare_address_prefix(trimmed) || looks_like_plain_english_prose(trimmed)
    {
        return false;
    }
    let chars = trimmed.chars().count();
    if chars >= 8 {
        return true;
    }
    chars >= 6
        && trimmed
            .bytes()
            .any(|b| b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'/' | b'+' | b'.' | b'='))
}

/// Redact non-address secrets across `text`, keeping ordinary and deferred
/// extracted secret values in separate budgets.
fn redact_non_address_secrets_split(
    text: &str,
    skip_unclosed_address: bool,
    extra_values: &[String],
) -> (String, CollectedSecrets) {
    let (merged, values) =
        find_non_address_secret_ranges_with_values(text, skip_unclosed_address, extra_values);
    let mut collected = CollectedSecrets::default();
    for val in values.extracted {
        collected.push_ordinary(&val);
    }
    for val in values.deferred {
        collected.push_deferred(&val);
    }
    if merged.is_empty() {
        return (text.to_owned(), collected);
    }
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for range in merged {
        out.push_str(&text[at..range.start]);
        out.push('…');
        at = range.end;
    }
    out.push_str(&text[at..]);
    (out, collected)
}

/// Redact non-address secrets across `text`, returning the redacted text and
/// the concrete non-deferred secret values found in this pass.
fn redact_non_address_secrets(
    text: &str,
    skip_unclosed_address: bool,
    extra_values: &[String],
) -> (String, Vec<String>) {
    let (merged, extracted) =
        find_non_address_secret_ranges(text, skip_unclosed_address, extra_values);
    if merged.is_empty() {
        return (text.to_owned(), extracted);
    }
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for range in merged {
        out.push_str(&text[at..range.start]);
        out.push('…');
        at = range.end;
    }
    out.push_str(&text[at..]);
    (out, extracted)
}

/// Redact non-address secrets across `src`, preserving original-byte provenance.
fn redact_non_address_secrets_tracked(
    src: Tracked,
    skip_unclosed_address: bool,
    extra_values: &[String],
) -> (Tracked, Vec<String>) {
    let (merged, extracted) =
        find_non_address_secret_ranges(&src.text, skip_unclosed_address, extra_values);
    if merged.is_empty() {
        return (src, extracted);
    }
    let mut dst = Tracked::with_capacity(src.text.len());
    let mut at = 0;
    for range in merged {
        dst.push_slice(&src, at..range.start);
        dst.push_ellipsis();
        at = range.end;
    }
    dst.push_slice(&src, at..src.text.len());
    (dst, extracted)
}

/// Whether `line` has a sign-in `@` delimiter (literal or JSON-escaped,
/// including `\/`-escaped schemes) at or after `after_offset`.
fn has_later_sign_in(line: &str, after_offset: usize) -> bool {
    if sign_in_at(line, false).is_some_and(|(_, at)| at >= after_offset) {
        return true;
    }
    if line.contains('\\') {
        let plain = unescape_addresses_tracked(&Tracked::new(line, 0), true);
        if sign_in_at(&plain.text, false)
            .is_some_and(|(_, at)| plain.origin[at].is_some_and(|orig| orig >= after_offset))
        {
            return true;
        }
        let mut view = TextView::Raw(line);
        for _ in 0..JSON_DECODE_LEVELS {
            let Some(decoded) = view.json_address_decoded() else { break };
            if sign_in_at(decoded.text(), false).is_some_and(|(_, at)| {
                decoded.origin_for_secret(at..at + 1, line).start >= after_offset
            }) {
                return true;
            }
            view = decoded;
        }
    }
    false
}

/// Whether `range` overlaps the `scheme://` or `scheme:/` prefix of an address
/// on its line (literal or JSON-escaped) without covering that address to its
/// end — so redacting `range` before address redaction would destroy the
/// address prefix and leave the rest of the address (e.g. a sign-in or query)
/// unredacted.
fn overlaps_address_prefix(text: &str, range: Range<usize>) -> bool {
    let line_start = text[..range.start].rfind('\n').map_or(0, |nl| nl + 1);
    let line_end = text[range.end..].find('\n').map_or(text.len(), |nl| range.end + nl);
    let line = &text[line_start..line_end];
    if !line.contains([':', '\\']) {
        return false;
    }
    let mut scan = 0;
    while let Some((colon, after)) = find_next_escaped_address(line, scan) {
        let scheme = scheme_at_end(&line[..colon]);
        let prefix_start = line_start + colon - scheme.len();
        let prefix_end = line_start + after;
        if prefix_start < range.end && range.start < prefix_end {
            let addr_end = line_start + after + address_end(&line[after..]);
            if range.start > prefix_start
                || range.end < addr_end
                || has_later_sign_in(line, range.end - line_start)
            {
                return true;
            }
        }
        scan = after;
    }
    false
}

/// Whether `offset` sits inside an unclosed address on its line (e.g. between
/// `https://` and `@`, or inside an address's path/query), including addresses
/// written with JSON escapes (`https:\/\/`, `https:\u002f\u002f`, `\u003a`,
/// `\u0040`, ...).
fn in_unclosed_address(text: &str, offset: usize) -> bool {
    let line_start = text[..offset].rfind('\n').map_or(0, |nl| nl + 1);
    let prefix = &text[line_start..offset];
    if !prefix.contains([':', '\\']) {
        return false;
    }
    let has_unclosed = |candidate: &str| {
        address_starts(candidate).any(|start| {
            let tail = &candidate[start.after..];
            let closed = is_closed_before_secret(start.scheme, tail)
                || tail
                    .match_indices('@')
                    .any(|(i, _)| is_closed_before_secret(start.scheme, &tail[i + 1..]));
            !closed
        })
    };
    let plain = unescape_addresses(prefix, true);
    if has_unclosed(&plain) {
        return true;
    }
    if prefix.contains("\\u") {
        let mut view = TextView::Raw(prefix);
        for _ in 0..JSON_DECODE_LEVELS {
            let Some(decoded) = view.json_address_decoded() else { break };
            if has_unclosed(decoded.text()) {
                return true;
            }
            view = decoded;
        }
    }
    false
}

fn find_ends_address_or_escaped(text: &str) -> Option<usize> {
    let mut scan = 0;
    while scan < text.len() {
        let rel = text[scan..].find(|c: char| ends_address(c) || c == '\\')?;
        let pos = scan + rel;
        if text.as_bytes()[pos] != b'\\' {
            return Some(pos);
        }
        if let Some((ch, _)) = escaped_delimiter_char(&text[pos..])
            && ends_address(ch)
        {
            return Some(pos);
        }
        let mut next = pos + 1;
        while next < text.len() && text.as_bytes()[next] == b'\\' {
            next += 1;
        }
        scan = next;
    }
    None
}

/// Whether `tail` (from right after `scheme://`, `scheme:/`, or `@`) ends its
/// address with a recognizable host before the end of `tail` — including a
/// single-label internal host that has already entered its path (`registry/pkg`).
fn is_closed_before_secret(scheme: &str, tail: &str) -> bool {
    let Some(end) = find_ends_address_or_escaped(tail) else {
        return false;
    };
    let token = &tail[..end];
    if starts_with_valid_host(scheme, token) {
        return true;
    }
    // A single-label internal host (`http://registry/pkg` or `http://intranet:8080/api`)
    // has already ended its authority once `/` starts the path, whereas an
    // unclosed userinfo sign-in (`https://user:pass `) has no `/`.
    let Some((authority, _)) = token.split_once('/') else {
        return false;
    };
    let host = match authority.split_once(':') {
        Some((h, port)) if is_valid_port(port) => h,
        Some(_) => return false,
        None => authority,
    };
    !host.is_empty()
        && !host.starts_with('-')
        && !host.ends_with('-')
        && !looks_like_token(host)
        && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Known single-word HTTP `Authorization` schemes preserved ahead of `…`.
const AUTH_SCHEMES: &[&str] = &[
    "bearer",
    "basic",
    "token",
    "digest",
    "dpop",
    "oauth",
    "apikey",
    "bot",
    "aws4-hmac-sha256",
    "negotiate",
    "ntlm",
    "hoba",
    "mutual",
    "mac",
    "hawk",
    "signature",
    "ssws",
    "splunk",
    "vapid",
];

fn strip_auth_scheme_prefix(value: &str) -> Option<usize> {
    let trimmed = value.trim();
    if AUTH_SCHEMES.iter().any(|known| trimmed.eq_ignore_ascii_case(known)) {
        // Bare auth scheme with no credential after it (e.g. `Authorization: Bearer `
        // when the token env var was empty): keep it visible so the failure is clear.
        return None;
    }
    let Some(ws) = value.find([' ', '\t']) else {
        return Some(0);
    };
    let scheme = &value[..ws];
    if !AUTH_SCHEMES.iter().any(|known| scheme.eq_ignore_ascii_case(known)) {
        return Some(0);
    }
    let rest_start = ws + value[ws..].bytes().take_while(|b| matches!(b, b' ' | b'\t')).count();
    Some(if rest_start < value.len() { rest_start } else { 0 })
}

/// Whether the quote at `quote_pos` opens a quoted argument/string rather than
/// closing an earlier one (`"hello"NPM_TOKEN=...`).
fn is_opening_quote(text: &str, quote_pos: usize) -> bool {
    quote_pos == 0 || !text.as_bytes()[quote_pos - 1].is_ascii_alphanumeric()
}

fn is_auth_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("authorization")
        || name.eq_ignore_ascii_case("proxy-authorization")
        || name.eq_ignore_ascii_case("proxy_authorization")
}

fn is_cookie_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("cookie") || name.eq_ignore_ascii_case("set-cookie")
}

fn is_secret_header_name(name: &str) -> bool {
    is_auth_header(name)
        || is_cookie_header(name)
        || (name.contains(['-', '_'])
            && (is_secret_key_name(name)
                || name.eq_ignore_ascii_case("x-auth")
                || name.eq_ignore_ascii_case("x_auth")))
        || matches!(
            name.to_ascii_lowercase().as_str(),
            "apikey"
                | "authtoken"
                | "passphrase"
                | "privatekey"
                | "secretkey"
                | "accesskey"
                | "pgpassword"
        )
}

/// Whether `raw_name` (env var, config key, CLI flag, JSON field, or `.npmrc`
/// key) names a credential/secret value rather than metadata (like
/// `MAX_TOKENS`, `TOKEN_FILE`, `SSH_AUTH_SOCK`, `PUBLIC_KEY`, `CACHE_KEY`).
pub fn is_secret_key_name(raw_name: &str) -> bool {
    if raw_name.contains("://") {
        return false;
    }
    let name = raw_name.trim_start_matches('-');
    // `.npmrc` keys look like `//registry.npmjs.org/:_authToken` or `:_auth`.
    let tail = name.rsplit_once(':').map_or(name, |(_, t)| t);
    let lower = tail.to_ascii_lowercase();
    if lower == "_auth" || lower.ends_with("__auth") {
        return true;
    }
    if lower == "authorization" || lower == "proxy-authorization" || lower == "proxy_authorization"
    {
        return true;
    }
    let mut segs = split_key_segments(tail);
    // Drop trailing pure-digit segments (`NPM_TOKEN_2`), encoding/value
    // wrappers (`PASSWORD_B64`, `API_KEY_BASE64`, `API_KEY_VALUE2`,
    // `TOKEN_VALUE`), and environment/scope qualifiers (`DATABASE_PASSWORD_PROD`,
    // `API_KEY_STAGING`), then strip trailing digits from the final word (`TOKEN2`).
    while segs.len() >= 2
        && segs.last().is_some_and(|s| {
            let stripped = s.trim_end_matches(|c: char| c.is_ascii_digit());
            matches!(s.as_str(), "b64" | "base64")
                || matches!(
                    stripped,
                    "" | "value"
                        | "hex"
                        | "raw"
                        | "plain"
                        | "plaintext"
                        | "encoded"
                        | "prod"
                        | "production"
                        | "staging"
                        | "stage"
                        | "stg"
                        | "dev"
                        | "development"
                        | "local"
                        | "preview"
                        | "qa"
                        | "uat"
                        | "sandbox"
                        | "live"
                        | "test"
                        | "ci"
                        | "primary"
                        | "secondary"
                        | "default"
                        | "ro"
                        | "rw"
                        | "read"
                        | "write"
                        | "admin"
                        | "internal"
                        | "external"
                        | "bedrock"
                )
        })
    {
        segs.pop();
    }
    if let Some(last) = segs.last_mut() {
        let trimmed = last.trim_end_matches(|c: char| c.is_ascii_digit());
        if !trimmed.is_empty() {
            *last = trimmed.to_owned();
        }
    }
    let Some(last) = segs.last().map(String::as_str) else {
        return false;
    };
    if matches!(
        last,
        "token"
            | "authtoken"
            | "apikey"
            | "secret"
            | "password"
            | "passwd"
            | "passphrase"
            | "credential"
            | "credentials"
            | "cookie"
            | "privatekey"
            | "secretkey"
            | "accesskey"
            | "signingkey"
            | "masterkey"
            | "encryptionkey"
            | "authkey"
            | "sessionkey"
            | "clientkey"
            | "appkey"
            | "licensekey"
            | "servicekey"
            | "sshkey"
            | "pgpassword"
    ) {
        return true;
    }
    // Rails `SECRET_KEY_BASE`.
    if segs.len() >= 3
        && segs[segs.len() - 3] == "secret"
        && segs[segs.len() - 2] == "key"
        && last == "base"
    {
        return true;
    }
    // Qualified short suffixes: `DB_PASS`, `MYSQL_PWD`, `GH_PAT`, `BASIC_AUTH`,
    // while keeping bare `PASS=12`, `PWD=/path`, `OLDPWD=/path`, `FILE_PAT=*.rs`,
    // `ENABLE_AUTH=true`, and `SSH_AUTH_SOCK=...` untouched.
    if segs.len() >= 2 {
        let prev = segs[segs.len() - 2].as_str();
        match last {
            "pass" => {
                return !matches!(
                    prev,
                    "by" | "test"
                        | "tests"
                        | "build"
                        | "check"
                        | "gate"
                        | "run"
                        | "first"
                        | "second"
                        | "next"
                        | "last"
                        | "prev"
                        | "skip"
                        | "force"
                        | "multi"
                        | "single"
                        | "two"
                        | "one"
                );
            }
            "pwd" => {
                return !matches!(
                    prev,
                    "old"
                        | "prev"
                        | "orig"
                        | "initial"
                        | "init"
                        | "start"
                        | "root"
                        | "work"
                        | "cur"
                        | "current"
                        | "base"
                        | "repo"
                        | "dir"
                        | "home"
                );
            }
            "pat" => {
                return !matches!(
                    prev,
                    "file"
                        | "glob"
                        | "regex"
                        | "match"
                        | "search"
                        | "filter"
                        | "ignore"
                        | "exclude"
                        | "include"
                        | "path"
                        | "name"
                        | "line"
                        | "text"
                        | "str"
                        | "string"
                        | "url"
                        | "com"
                );
            }
            "auth" => {
                return matches!(
                    prev,
                    "basic"
                        | "bearer"
                        | "http"
                        | "proxy"
                        | "npm"
                        | "docker"
                        | "registry"
                        | "api"
                        | "client"
                        | "server"
                        | "db"
                        | "database"
                        | "redis"
                        | "smtp"
                        | "mail"
                        | "ftp"
                        | "git"
                        | "github"
                        | "gitlab"
                        | "ssh"
                        | "oauth"
                        | "jwt"
                        | "token"
                        | "session"
                        | "user"
                        | "admin"
                        | "service"
                        | "app"
                        | "webhook"
                        | "cloud"
                        | "aws"
                        | "gcp"
                        | "azure"
                        | "cf"
                        | "cloudflare"
                        | "header"
                );
            }
            _ => {}
        }
    }
    if last == "key" && segs.len() >= 2 {
        let prev = segs[segs.len() - 2].as_str();
        return matches!(
            prev,
            "api"
                | "secret"
                | "access"
                | "private"
                | "signing"
                | "master"
                | "encryption"
                | "encrypt"
                | "decrypt"
                | "decryption"
                | "auth"
                | "session"
                | "client"
                | "app"
                | "service"
                | "license"
                | "token"
                | "bearer"
                | "oauth"
                | "jwt"
                | "hmac"
                | "webhook"
                | "ssh"
                | "gpg"
                | "pgp"
                | "tls"
                | "ssl"
                | "pem"
                | "rsa"
                | "ed25519"
                | "ecdsa"
                | "consumer"
                | "shared"
                | "pat"
                | "bot"
                | "deploy"
                | "admin"
                | "root"
                | "db"
                | "database"
                | "redis"
                | "stripe"
                | "openai"
                | "anthropic"
                | "claude"
                | "codex"
                | "gemini"
                | "google"
                | "mistral"
                | "vertex"
                | "openrouter"
                | "deepseek"
                | "omlx"
                | "ptrack"
                | "cloudflare"
                | "linear"
                | "github"
                | "gitlab"
                | "aws"
                | "gcp"
                | "azure"
        );
    }
    false
}

/// Split a key name on separators (`_`, `-`, `.`, `/`, `:`) and camelCase
/// boundaries into lowercase segments.
fn split_key_segments(name: &str) -> Vec<String> {
    let mut segs = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = name.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_ascii_alphanumeric() {
            if !current.is_empty() {
                segs.push(std::mem::take(&mut current));
            }
            continue;
        }
        let prev_lower = i > 0 && chars[i - 1].is_ascii_lowercase();
        let next_lower = i + 1 < chars.len() && chars[i + 1].is_ascii_lowercase();
        let prev_upper = i > 0 && chars[i - 1].is_ascii_uppercase();
        if c.is_ascii_uppercase()
            && !current.is_empty()
            && (prev_lower || (prev_upper && next_lower))
        {
            segs.push(std::mem::take(&mut current));
        }
        current.push(c.to_ascii_lowercase());
    }
    if !current.is_empty() {
        segs.push(current);
    }
    segs
}

/// Values that are clearly booleans, null/undefined, empty, or already redacted.
pub(crate) fn is_benign_value(val: &str) -> bool {
    let trimmed = val.trim();
    if trimmed.is_empty() || trimmed == "…" {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "true"
            | "false"
            | "null"
            | "none"
            | "nil"
            | "undefined"
            | "[redacted]"
            | "<redacted>"
            | "redacted"
            | "***"
            | "****"
    )
}

/// Whether `val` is an unexpanded shell variable reference for `key` (such as
/// `NPM_TOKEN=$NPM_TOKEN`, `NPM_TOKEN=${NPM_TOKEN}`, or `${NPM_TOKEN}` in
/// `.npmrc`), rather than a literal password starting with `$` like `$buildpass`.
fn is_shell_var_reference(key: &str, val: &str) -> bool {
    let trimmed = val.trim();
    let Some(rest) = trimmed.strip_prefix('$') else {
        return false;
    };
    if let Some(braced) = rest.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        return !braced.is_empty()
            && braced.bytes().next().is_some_and(|b| b.is_ascii_uppercase() || b == b'_')
            && braced.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    }
    // Unbraced `$VAR` is only exempted when it literally echoes the assignment's
    // own uppercase key name (`NPM_TOKEN=$NPM_TOKEN`), so `PASSWORD=$buildpass`
    // in `env` output is still redacted.
    let key_tail = key.trim_start_matches('-').rsplit_once(':').map_or(key, |(_, t)| t);
    !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && rest.eq_ignore_ascii_case(key_tail)
}

/// Whether `val` looks like plain English error/validation prose (3+ ASCII
/// letter words with no digits, `=`, `/`, `+`, `_`, `-`, or long token-like
/// runs), such as `permission denied for deployment to staging` or
/// `This field is required.`.
fn looks_like_plain_english_prose(val: &str) -> bool {
    let mut words = 0usize;
    for raw in val.split_whitespace() {
        let word = raw.trim_end_matches(['.', ',', ';', '!', '?']);
        if word.is_empty()
            || word.len() >= 20
            || !word.bytes().all(|b| b.is_ascii_alphabetic() || b == b'\'')
        {
            return false;
        }
        words += 1;
    }
    words >= 3
}

/// Detector 1: PEM and PGP armored private key blocks (whole or truncated
/// before `END`).
fn find_pem_private_keys(text: &str, out: &mut Vec<Range<usize>>) {
    static BEGIN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----").unwrap()
    });
    static END: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----").unwrap()
    });
    if !text.contains("-----") {
        return;
    }
    let mut scan = 0;
    while let Some(begin) = BEGIN.find_at(text, scan) {
        let mut body_start = begin.end();
        while let Some(b) = text.as_bytes().get(body_start) {
            if matches!(b, b'\r' | b'\n') {
                body_start += 1;
            } else {
                break;
            }
        }
        if let Some(end) = END.find_at(text, begin.end()) {
            let mut body_end = end.start();
            while body_end > body_start && matches!(text.as_bytes()[body_end - 1], b'\r' | b'\n') {
                body_end -= 1;
            }
            if body_start < body_end && text[body_start..body_end].trim() != "…" {
                out.push(body_start..body_end);
            }
            scan = end.end();
        } else {
            // Truncated before the END line: hide all following PEM/PGP body lines.
            let mut pos = body_start;
            let mut body_end = body_start;
            while pos < text.len() {
                let line_end = text[pos..].find('\n').map_or(text.len(), |i| pos + i + 1);
                let line = text[pos..line_end].trim_end_matches(['\r', '\n']);
                // Stop before a closing quote if this key block sits inside a string.
                let (content, closed_quote) = match line.find(['"', '\'']) {
                    Some(q) => (&line[..q], true),
                    None => (line, false),
                };
                let trimmed = content.trim();
                let is_armor_line = trimmed.is_empty()
                    || trimmed.starts_with("Proc-Type:")
                    || trimmed.starts_with("DEK-Info:")
                    || trimmed.starts_with("Version:")
                    || trimmed.starts_with("Comment:")
                    || trimmed.starts_with("Charset:")
                    || trimmed.starts_with("Hash:")
                    || trimmed.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b' ' | b'\t')
                    });
                if !is_armor_line {
                    break;
                }
                if !trimmed.is_empty() {
                    body_end = pos + content.trim_end().len();
                }
                pos = line_end;
                if closed_quote {
                    break;
                }
            }
            if body_start < body_end && text[body_start..body_end].trim() != "…" {
                out.push(body_start..body_end);
            }
            scan = pos.max(begin.end());
        }
    }
}

/// Detector 2: HTTP auth/cookie/secret headers and quoted JSON/dict secret
/// fields (`"npm_token": "..."`, `"Authorization": "Bearer ..."`,
/// `"token": 834792`, `"Cookie": ["sid=...", "..."]`).
fn find_secret_headers_and_json_fields(text: &str, out: &mut Vec<Range<usize>>) {
    // 2a. Quoted key: value (JSON / Python / JS object literals), allowing
    // arbitrary whitespace (including newlines) around `:`, quoted string
    // values, bare numeric values, and JSON/list arrays of string/numeric values.
    static QUOTED_FIELD: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(["'])([A-Za-z0-9_./:-]{2,80})["']\s*:\s*"#).unwrap());
    for cap in QUOTED_FIELD.captures_iter(text) {
        let Some(kq_m) = cap.get(1) else { continue };
        let Some(name_m) = cap.get(2) else { continue };
        let Some(full_m) = cap.get(0) else { continue };
        let kq = kq_m.as_str().as_bytes()[0];
        // Closing quote of the key must match its opening quote.
        if text.as_bytes().get(name_m.end()) != Some(&kq) {
            continue;
        }
        let name = name_m.as_str();
        if !(is_secret_header_name(name) || is_secret_key_name(name)) {
            continue;
        }
        let val_pos = full_m.end();
        let Some(&first) = text.as_bytes().get(val_pos) else { continue };
        match first {
            b'"' | b'\'' => {
                // Support YAML quoted keys (`'X-Api-Key': 'team''privatepart'`
                // or multiline `'X-Api-Key': 'orchid\n  privatepart'`) when the
                // quoted key starts a YAML line and the quoted scalar ends its
                // line (optionally followed by a `#` comment).
                let mut handled_yaml = false;
                if is_yaml_line_key_start(text, kq_m.start()) {
                    let key_indent = line_indent_at(text, kq_m.start());
                    let content_start = val_pos + 1;
                    let close = scan_yaml_quoted_end(text, content_start, first, key_indent);
                    if text.as_bytes().get(close) == Some(&first)
                        && yaml_trailing_ends_line(text, close + 1)
                    {
                        let mut span_start = content_start;
                        let mut keep = true;
                        if is_auth_header(name) {
                            match strip_auth_scheme_prefix(&text[span_start..close]) {
                                Some(skip) => span_start += skip,
                                None => keep = false,
                            }
                        }
                        let val = &text[span_start..close];
                        if keep && !is_benign_value(val) {
                            out.push(span_start..close);
                        }
                        handled_yaml = true;
                    }
                }
                if !handled_yaml {
                    push_quoted_json_value(text, val_pos, first, is_auth_header(name), false, out);
                }
            }
            b'[' => {
                let is_header = is_auth_header(name) || is_cookie_header(name);
                collect_secret_array_values(
                    text,
                    val_pos + 1,
                    is_auth_header(name),
                    !is_header,
                    out,
                );
            }
            b'0'..=b'9' | b'-' => {
                if let Some(num_end) = scan_json_number_end(text, val_pos)
                    && !is_benign_value(&text[val_pos..num_end])
                {
                    out.push(val_pos..num_end);
                }
            }
            _ => {}
        }
    }

    // 2b. HTTP headers (`Authorization: ...`, `Cookie: ...`, `X-Api-Key: ...`)
    // and start-of-line YAML/config fields (`  NPM_TOKEN: ...`, `password: ...`,
    // `api_key: "demo-123"`).
    static HEADER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)([A-Za-z][A-Za-z0-9_-]{1,63})[ \t]*(:)[ \t]*").unwrap());
    for cap in HEADER.captures_iter(text) {
        let Some(name_m) = cap.get(1) else { continue };
        let Some(colon_m) = cap.get(2) else { continue };
        let Some(full_m) = cap.get(0) else { continue };
        let name = name_m.as_str();
        let at_yaml_key_start = is_yaml_line_key_start(text, name_m.start());
        let is_header = is_secret_header_name(name);
        let is_yaml_secret = !is_header && at_yaml_key_start && is_secret_key_name(name);
        if !is_header && !is_yaml_secret {
            continue;
        }
        // Word boundary before header name (reject `Unauthorized:`, `foo.cookie:`, `https://.../x-api-key:`).
        let before = name_m.start().checked_sub(1).map(|i| text.as_bytes()[i]);
        if before.is_some_and(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'/' | b'.' | b':')
        }) {
            continue;
        }
        // Skip URL schemes (`foo://`), where `//` immediately follows `:` with
        // no space, while still redacting header values like `X-Api-Key: //abc`.
        if text[colon_m.end()..].starts_with("//") {
            continue;
        }
        let outer_quote = name_m
            .start()
            .checked_sub(1)
            .filter(|&i| matches!(text.as_bytes()[i], b'"' | b'\'') && is_opening_quote(text, i))
            .map(|i| text.as_bytes()[i]);
        if outer_quote.is_some() && text.as_bytes().get(name_m.end()) == outer_quote.as_ref() {
            continue;
        }
        let mut val_start = full_m.end();
        // Support HTTP folded Authorization headers (`Authorization:\n  Basic ...`
        // or `Authorization:\n  Custom ...`).
        let folded_continuation = |from: usize| -> Option<(usize, usize)> {
            let rest = &text[from..];
            let after_break = rest
                .strip_prefix("\r\n")
                .or_else(|| rest.strip_prefix('\n'))
                .or_else(|| rest.strip_prefix('\r'))?;
            let indent = after_break.bytes().take_while(|b| matches!(b, b' ' | b'\t')).count();
            if indent == 0 {
                return None;
            }
            let start = text.len() - after_break.len() + indent;
            let mut end = scan_unquoted_header_end(text, start);
            while end > start && matches!(text.as_bytes()[end - 1], b' ' | b'\t') {
                end -= 1;
            }
            (start < end).then_some((start, end))
        };
        if is_auth_header(name)
            && outer_quote.is_none()
            && let Some((cont_start, _)) = folded_continuation(val_start)
        {
            val_start = cont_start;
        }
        // YAML/config fields with quoted values (`api_key: "demo-123"`) keep their
        // surrounding quotes cleanly when the closing quote ends the value on its
        // line (supporting YAML doubled `''` apostrophes and trailing `#`
        // comments); otherwise fall through to the unquoted header scanner past
        // the closing quote so nothing inside or after an internal quote leaks.
        let mut yaml_unquoted_resume: Option<usize> = None;
        if at_yaml_key_start
            && outer_quote.is_none()
            && let Some(&q @ (b'"' | b'\'')) = text.as_bytes().get(val_start)
        {
            let key_indent = line_indent_at(text, name_m.start());
            let content_start = val_start + 1;
            let close = scan_yaml_quoted_end(text, content_start, q, key_indent);
            let has_close = text.as_bytes().get(close) == Some(&q);
            let ends_line = has_close && yaml_trailing_ends_line(text, close + 1);
            if ends_line {
                let mut span_start = content_start;
                let mut keep = true;
                if is_auth_header(name) {
                    match strip_auth_scheme_prefix(&text[span_start..close]) {
                        Some(skip) => span_start += skip,
                        None => keep = false,
                    }
                }
                let val = &text[span_start..close];
                if keep
                    && !val.trim().is_empty()
                    && val.trim() != "…"
                    && (is_auth_header(name)
                        || is_cookie_header(name)
                        || (!is_benign_value(val)
                            && !is_shell_var_reference(name, val)
                            && !matches!(
                                val.trim().to_ascii_lowercase().as_str(),
                                "missing" | "required" | "not set" | "empty" | "unset"
                            )))
                {
                    out.push(span_start..close);
                }
                continue;
            }
            yaml_unquoted_resume = Some(if has_close { close + 1 } else { close });
        }
        let mut val_end = match outer_quote {
            Some(q) => scan_outer_quoted_end(text, val_start, q),
            None => match yaml_unquoted_resume {
                Some(resume) => scan_unquoted_header_end(text, resume),
                None => scan_unquoted_header_end(text, val_start),
            },
        };
        let raw_line_end = val_end;
        while val_end > val_start && matches!(text.as_bytes()[val_end - 1], b' ' | b'\t') {
            val_end -= 1;
        }
        let mut had_auth_scheme = false;
        if is_auth_header(name) {
            match strip_auth_scheme_prefix(&text[val_start..val_end]) {
                Some(skip) => {
                    had_auth_scheme = skip > 0;
                    val_start += skip;
                }
                None if outer_quote.is_none() => {
                    // Folded credential on the indented line after a bare auth
                    // scheme (`Authorization: Basic\r\n  YWxpY2U6c2VjcmV0`).
                    if let Some((cont_start, cont_end)) = folded_continuation(raw_line_end) {
                        had_auth_scheme = true;
                        val_start = cont_start;
                        val_end = cont_end;
                    } else {
                        continue;
                    }
                }
                None => continue,
            }
        }
        let val = &text[val_start..val_end];
        if val.trim().is_empty() || val.trim() == "…" {
            continue;
        }
        // Keep plain English diagnostic prose after `Authorization:` when no
        // HTTP auth scheme was used (e.g. `Authorization: permission denied for
        // deployment to staging`).
        if is_auth_header(name) && !had_auth_scheme && looks_like_plain_english_prose(val) {
            continue;
        }
        // For custom hyphenated headers (`api-token: missing`) and YAML fields,
        // avoid hiding benign error words or placeholders.
        if !is_auth_header(name)
            && !is_cookie_header(name)
            && (is_benign_value(val)
                || is_shell_var_reference(name, val)
                || matches!(
                    val.trim().to_ascii_lowercase().as_str(),
                    "missing" | "required" | "not set" | "empty" | "unset"
                ))
        {
            continue;
        }
        out.push(val_start..val_end);
    }
}

/// Whether `pos` starts a YAML/config key on its line (preceded on that line
/// only by indentation and an optional `- ` list marker), so prose like
/// `SyntaxError: Unexpected token: '}'` is never mistaken for a YAML field.
fn is_yaml_line_key_start(text: &str, pos: usize) -> bool {
    let line_start = text[..pos].rfind('\n').map_or(0, |nl| nl + 1);
    let prefix = text[line_start..pos].trim_start_matches([' ', '\t']);
    prefix.is_empty()
        || prefix
            .strip_prefix('-')
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| matches!(b, b' ' | b'\t')))
}

/// Push the value span of a quoted string starting at `quote_pos` (`"` or `'`)
/// and return the byte index right after its closing quote.
fn push_quoted_json_value(
    text: &str,
    quote_pos: usize,
    quote: u8,
    auth_header: bool,
    skip_validation_prose: bool,
    out: &mut Vec<Range<usize>>,
) -> usize {
    let val_start_raw = quote_pos + 1;
    let val_end = scan_quoted_string_end(text, val_start_raw, quote);
    let mut val_start = val_start_raw;
    let mut keep = true;
    if auth_header {
        match strip_auth_scheme_prefix(&text[val_start..val_end]) {
            Some(skip) => val_start += skip,
            None => keep = false,
        }
    }
    let val = &text[val_start..val_end];
    if keep
        && !is_benign_value(val)
        && !(skip_validation_prose && looks_like_plain_english_prose(val))
    {
        out.push(val_start..val_end);
    }
    if text.as_bytes().get(val_end) == Some(&quote) { val_end + 1 } else { val_end }
}

/// Scan a JSON/list array body (starting right after `[`) for a secret header
/// or field (`{"Cookie":["sid=...","..."]}`), redacting each string or numeric
/// item until the closing `]`. When `skip_validation_prose` is true (for
/// non-header fields such as `{"errors":{"password":["This field is required."]}}`),
/// plain English validation sentences stay visible.
fn collect_secret_array_values(
    text: &str,
    mut pos: usize,
    auth_header: bool,
    skip_validation_prose: bool,
    out: &mut Vec<Range<usize>>,
) {
    let bytes = text.as_bytes();
    while pos < bytes.len() {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= bytes.len() || bytes[pos] == b']' {
            break;
        }
        match bytes[pos] {
            b'"' | b'\'' => {
                let next = push_quoted_json_value(
                    text,
                    pos,
                    bytes[pos],
                    auth_header,
                    skip_validation_prose,
                    out,
                );
                pos = next.max(pos + 1);
            }
            b'0'..=b'9' | b'-' => {
                let Some(num_end) = scan_json_number_end(text, pos) else { break };
                if !is_benign_value(&text[pos..num_end]) {
                    out.push(pos..num_end);
                }
                pos = num_end;
            }
            _ if text[pos..].starts_with("null") => pos += 4,
            _ if text[pos..].starts_with("true") => pos += 4,
            _ if text[pos..].starts_with("false") => pos += 5,
            _ => break,
        }
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos < bytes.len() && bytes[pos] == b',' {
            pos += 1;
        } else {
            break;
        }
    }
}

/// Scan a JSON number starting at `start`, returning its end offset when
/// followed by a JSON delimiter, whitespace, or end of text.
fn scan_json_number_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = start;
    if bytes.get(i) == Some(&b'-') {
        i += 1;
    }
    let digits_start = i;
    while bytes.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    if i == digits_start {
        return None;
    }
    if bytes.get(i) == Some(&b'.') {
        let frac_start = i + 1;
        let mut j = frac_start;
        while bytes.get(j).is_some_and(u8::is_ascii_digit) {
            j += 1;
        }
        if j == frac_start {
            return None;
        }
        i = j;
    }
    if bytes.get(i).is_some_and(|b| matches!(b, b'e' | b'E')) {
        let mut j = i + 1;
        if bytes.get(j).is_some_and(|b| matches!(b, b'+' | b'-')) {
            j += 1;
        }
        let exp_start = j;
        while bytes.get(j).is_some_and(u8::is_ascii_digit) {
            j += 1;
        }
        if j == exp_start {
            return None;
        }
        i = j;
    }
    match bytes.get(i) {
        None => Some(i),
        Some(&b) if b.is_ascii_whitespace() || matches!(b, b',' | b'}' | b']') => Some(i),
        _ => None,
    }
}

/// Advance past a backslash and the single UTF-8 character that follows it.
fn advance_escaped_char(text: &str, backslash_pos: usize) -> usize {
    let next = backslash_pos + 1;
    match text.get(next..).and_then(|s| s.chars().next()) {
        Some(ch) => next + ch.len_utf8(),
        None => next.min(text.len()),
    }
}

/// Byte indentation (spaces/tabs) before `pos` on its line.
fn line_indent_at(text: &str, pos: usize) -> usize {
    let line_start = text[..pos].rfind('\n').map_or(0, |nl| nl + 1);
    text[line_start..pos].bytes().take_while(|b| matches!(b, b' ' | b'\t')).count()
}

/// Whether `text[after_quote..]` ends the YAML scalar on its line (only
/// horizontal whitespace, optionally followed by a `#` YAML comment).
fn yaml_trailing_ends_line(text: &str, after_quote: usize) -> bool {
    let rest = &text[after_quote..];
    let eol = rest.find(['\r', '\n']).unwrap_or(rest.len());
    let trailing = &rest[..eol];
    let ws_trimmed = trailing.trim_start_matches([' ', '\t']);
    ws_trimmed.is_empty() || (ws_trimmed.len() < trailing.len() && ws_trimmed.starts_with('#'))
}

/// Decode YAML `\xHH` hex escapes (and `\\`/`\"`) inside a double-quoted YAML
/// scalar so bare repeats of the decoded value match too.
fn decode_yaml_hex_escapes(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'\\' => {
                    out.push('\\');
                    i += 2;
                    continue;
                }
                b'"' => {
                    out.push('"');
                    i += 2;
                    continue;
                }
                b'x' if i + 3 < bytes.len() => {
                    if let Some(hex) = s.get(i + 2..i + 4)
                        && hex.bytes().all(|b| b.is_ascii_hexdigit())
                        && let Ok(code) = u8::from_str_radix(hex, 16)
                    {
                        out.push(char::from(code));
                        i += 4;
                        continue;
                    }
                }
                _ => {}
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Fold a multiline YAML quoted scalar into its decoded single-line value
/// (collapsing single line breaks plus surrounding horizontal whitespace into
/// one space, honoring `''` in single quotes and `\xHH` / escaped line breaks
/// in double quotes) so bare repeats of the parsed value match too.
fn fold_yaml_multiline_scalar(candidate: &str, quote: u8) -> Option<String> {
    let mut out = String::with_capacity(candidate.len());
    let bytes = candidate.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\n' || bytes[i] == b'\r' {
            let trailing_bs = out.bytes().rev().take_while(|&b| b == b'\\').count();
            let escaped_break = quote == b'"' && trailing_bs % 2 == 1;
            if escaped_break {
                out.pop();
            } else {
                while out.ends_with([' ', '\t']) {
                    out.pop();
                }
            }
            let mut breaks = 0usize;
            while i < bytes.len() {
                if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
                    breaks += 1;
                    i += 2;
                } else if bytes[i] == b'\n' || bytes[i] == b'\r' {
                    breaks += 1;
                    i += 1;
                } else if matches!(bytes[i], b' ' | b'\t') {
                    i += 1;
                } else {
                    break;
                }
            }
            if !escaped_break {
                if breaks == 1 {
                    out.push(' ');
                } else if breaks > 1 {
                    return None;
                }
            }
            continue;
        }
        let ch = candidate[i..].chars().next()?;
        out.push(ch);
        i += ch.len_utf8();
    }
    let decoded = match quote {
        b'\'' if out.contains("''") => out.replace("''", "'"),
        b'"' if out.contains('\\') => decode_yaml_hex_escapes(&out),
        _ => out,
    };
    (!decoded.contains(['\n', '\r'])).then_some(decoded)
}

/// Scan the end of a quoted YAML scalar starting at `start` (right after its
/// opening quote `quote`), honoring `\"` inside double quotes, YAML doubled
/// `''` apostrophes inside single quotes, and indented multiline YAML
/// continuations (only when a matching closing quote is reached before an
/// unindented line; otherwise falls back to the first line break).
fn scan_yaml_quoted_end(text: &str, start: usize, quote: u8, key_indent: usize) -> usize {
    let bytes = text.as_bytes();
    let mut i = start;
    let mut first_eol: Option<usize> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' || b == b'\r' {
            if first_eol.is_none() {
                first_eol = Some(i);
            }
            let next_line =
                if b == b'\r' && bytes.get(i + 1) == Some(&b'\n') { i + 2 } else { i + 1 };
            let next_indent =
                bytes[next_line..].iter().take_while(|&&c| matches!(c, b' ' | b'\t')).count();
            let after_indent = next_line + next_indent;
            let is_blank =
                after_indent < bytes.len() && matches!(bytes[after_indent], b'\r' | b'\n');
            if !is_blank && next_indent <= key_indent {
                return first_eol.unwrap();
            }
            i = after_indent;
            continue;
        }
        if quote == b'"' && b == b'\\' && i + 1 < bytes.len() {
            i = advance_escaped_char(text, i);
            continue;
        }
        if b == quote {
            if quote == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            return i;
        }
        i += 1;
    }
    first_eol.unwrap_or(i)
}

/// Scan the end of a quoted string body starting at `start` (right after the
/// opening quote `quote`), respecting `\` escapes and stopping at `\r`/`\n` if
/// unclosed.
fn scan_quoted_string_end(text: &str, start: usize, quote: u8) -> usize {
    let bytes = text.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' || b == b'\r' {
            return i;
        }
        if b == b'\\' && i + 1 < bytes.len() {
            i = advance_escaped_char(text, i);
            continue;
        }
        if b == quote {
            return i;
        }
        i += 1;
    }
    i
}

/// Whether a quote on a later line looks like an opening quote for a new
/// diagnostic token (such as `cannot open "config.toml"`) rather than the
/// closing quote of an earlier multiline assignment.
fn looks_like_new_opening_quote(text: &str, quote_pos: usize) -> bool {
    let prev_opens = quote_pos == 0
        || text.as_bytes().get(quote_pos - 1).is_some_and(|&b| {
            b.is_ascii_whitespace() || matches!(b, b'(' | b'[' | b'{' | b'=' | b':')
        });
    let next_starts_word = text
        .get(quote_pos + 1..)
        .and_then(|s| s.chars().next())
        .is_some_and(|c| c.is_alphanumeric() || matches!(c, '/' | '.' | '_' | '-'));
    prev_opens && next_starts_word
}

/// Like [`scan_quoted_string_end`], but allows a closed multiline quoted value
/// (`PASSWORD="first\nsecond"` or `PASSWORD=$'first\nsecond'`) to span lines;
/// if no closing quote exists before EOF, or a later line opens a fresh quoted
/// diagnostic token (`cannot open "config.toml"`), falls back to the first line
/// break so an unclosed quote never swallows subsequent diagnostics.
fn scan_quoted_string_end_multiline(text: &str, start: usize, quote: u8) -> usize {
    let bytes = text.as_bytes();
    let mut i = start;
    let mut first_break = None;
    while i < bytes.len() {
        let b = bytes[i];
        if (b == b'\n' || b == b'\r') && first_break.is_none() {
            first_break = Some(i);
        }
        if b == b'\\' && i + 1 < bytes.len() {
            i = advance_escaped_char(text, i);
            continue;
        }
        if b == quote {
            if let Some(brk) = first_break
                && looks_like_new_opening_quote(text, i)
            {
                return brk;
            }
            return i;
        }
        i += 1;
    }
    first_break.unwrap_or(i)
}

/// Scan the end of a value inside an outer-quoted shell argument such as
/// `-H 'Authorization: Bearer tok'` or `export 'NPM_TOKEN=a'\''b'`.
fn scan_outer_quoted_end(text: &str, start: usize, quote: u8) -> usize {
    scan_outer_quoted_end_inner(text, start, quote, false)
}

/// Like [`scan_outer_quoted_end`], allowing closed multiline shell-quoted
/// assignments (`PASSWORD='first\nsecond'` or `+ export 'CLIENT_SECRET=first\nsecond'`)
/// while falling back to the first line break if unclosed.
fn scan_outer_quoted_end_multiline(text: &str, start: usize, quote: u8) -> usize {
    scan_outer_quoted_end_inner(text, start, quote, true)
}

fn scan_outer_quoted_end_inner(text: &str, start: usize, quote: u8, multiline: bool) -> usize {
    let bytes = text.as_bytes();
    let mut i = start;
    let mut first_break = None;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' || b == b'\r' {
            if !multiline {
                return i;
            }
            if first_break.is_none() {
                first_break = Some(i);
            }
        }
        if quote == b'"' && b == b'\\' && i + 1 < bytes.len() {
            i = advance_escaped_char(text, i);
            continue;
        }
        if b == quote {
            // POSIX shell `set -x` encodes an embedded single quote as `'\''`
            // (or adjacent quoted segments `'a'"'"'b'`). Keep scanning if
            // immediately continued without whitespace/delimiter.
            if quote == b'\'' && text[i..].starts_with(r"'\''") {
                i += 4;
                continue;
            }
            if quote == b'\'' && text[i..].starts_with("'\"'\"'") {
                i += 5;
                continue;
            }
            if let Some(brk) = first_break
                && looks_like_new_opening_quote(text, i)
            {
                return brk;
            }
            return i;
        }
        i += 1;
    }
    first_break.unwrap_or(i)
}

/// Scan the end of an unquoted HTTP header value, stopping at EOL, literal
/// JSON `\n`/`\r`, or an unmatched outer JSON closing `"` (preserving in-value
/// quoted parameters such as `Digest username="Mufasa", response="..."`).
fn scan_unquoted_header_end(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let mut i = start;
    let mut in_double = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' || b == b'\r' {
            return i;
        }
        if b == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if matches!(next, b'n' | b'r') {
                return i;
            }
            i = advance_escaped_char(text, i);
            continue;
        }
        if b == b'"' {
            if !in_double {
                let after = bytes.get(i + 1).copied();
                let closes_outer_json = after.is_none()
                    || after.is_some_and(|c| matches!(c, b',' | b'}' | b']' | b':'));
                if closes_outer_json {
                    return i;
                }
                in_double = true;
            } else {
                in_double = false;
            }
        }
        i += 1;
    }
    i
}

/// Words that commonly follow `bearer` in English error prose (`missing bearer
/// token`, `bearer authentication required`) and are never real credentials.
fn is_bearer_prose_word(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "token"
            | "tokens"
            | "auth"
            | "authentication"
            | "authorization"
            | "header"
            | "headers"
            | "scheme"
            | "credential"
            | "credentials"
            | "required"
            | "missing"
            | "invalid"
            | "expired"
            | "expected"
            | "failed"
            | "format"
            | "prefix"
            | "type"
            | "mode"
            | "only"
            | "is"
            | "was"
            | "not"
            | "for"
            | "of"
            | "to"
            | "in"
            | "from"
            | "or"
            | "and"
    )
}

fn looks_like_bearer_token(tok: &str) -> bool {
    let has_digit = tok.contains(|c: char| c.is_ascii_digit());
    (has_digit && tok.len() >= 8 || tok.len() >= 20)
        && !tok.contains("://")
        && !tok.contains(':')
        && !tok.trim_end_matches('=').contains('=')
}

/// Whether a short standalone line right after a wrapped Bearer token looks
/// like its final wrapped fragment (such as `Z9q` or `aB==`), rather than a
/// plain English word (`failed`, `not found`).
fn looks_like_wrapped_bearer_tail(tok: &str, after: &str) -> bool {
    if tok.is_empty()
        || tok == "…"
        || tok.contains("://")
        || tok.contains(':')
        || tok.trim_end_matches('=').contains('=')
    {
        return false;
    }
    let rest = after.trim_start_matches([' ', '\t']);
    let alone_on_line = rest.is_empty() || rest.starts_with(['\r', '\n']);
    if !alone_on_line {
        return false;
    }
    if !tok
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-'))
    {
        return false;
    }
    let has_digit = tok.bytes().any(|b| b.is_ascii_digit());
    let has_upper = tok.bytes().any(|b| b.is_ascii_uppercase());
    let has_lower = tok.bytes().any(|b| b.is_ascii_lowercase());
    has_digit || (has_upper && has_lower) || tok.ends_with('=') || tok.contains(['+', '/'])
}

fn is_line_break(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

/// Detector 3: standalone `Bearer <token>` (in quotes, across wrapped lines,
/// or in JSON/colored output via `TextView`).
fn find_bearer_tokens(text: &str, out: &mut Vec<Range<usize>>) {
    static BEARER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)b(?:\r?\n)?e(?:\r?\n)?a(?:\r?\n)?r(?:\r?\n)?e(?:\r?\n)?r").unwrap()
    });
    let mut last_end = 0usize;
    for m in BEARER.find_iter(text) {
        if m.start() < last_end {
            continue;
        }
        // Word boundary before `Bearer`.
        if let Some(prev) = text[..m.start()].chars().next_back()
            && (prev.is_ascii_alphanumeric() || prev == '_')
        {
            continue;
        }
        let (gap_len, has_break) = scan_whitespace(&text[m.end()..]);
        if gap_len == 0 {
            continue;
        }
        let quotes_at = m.end() + gap_len;
        let open_len = opening_quotes_len(&text[quotes_at..]);
        let start = quotes_at + open_len;
        let tok_len = scan_bearer_token_len(&text[start..]);
        if tok_len == 0 {
            continue;
        }
        let token = &text[start..start + tok_len];
        let mut at = start + tok_len;
        let after_quote_prose = start > quotes_at
            && (!token.contains(char::is_alphanumeric)
                || text[at..].starts_with(char::is_whitespace) && !looks_like_bearer_token(token));
        if token == "…"
            || after_quote_prose
            || (has_break && !looks_like_bearer_token(token))
            || (!has_break && start == quotes_at && is_bearer_prose_word(token))
        {
            continue;
        }
        // Wrapped multi-line token continuation (only when the continuation
        // stands alone on its line so an error code like `TS2307-error failed`
        // on the next line is never swallowed).
        let mut current = token;
        while looks_like_bearer_token(current) {
            let (next_gap, next_break) = scan_whitespace(&text[at..]);
            if !next_break {
                break;
            }
            let next_start = at + next_gap;
            let next_len = scan_bearer_token_len(&text[next_start..]);
            let next_tok = &text[next_start..next_start + next_len];
            let after_next = &text[next_start + next_len..];
            let rest = after_next.trim_start_matches([' ', '\t']);
            let alone_on_line = rest.is_empty() || rest.starts_with(['\r', '\n']);
            if alone_on_line && looks_like_bearer_token(next_tok) {
                at = next_start + next_len;
                current = next_tok;
            } else if looks_like_wrapped_bearer_tail(next_tok, after_next) {
                at = next_start + next_len;
                break;
            } else {
                break;
            }
        }
        out.push(start..at);
        last_end = at;
    }
}

fn scan_whitespace(text: &str) -> (usize, bool) {
    let mut len = 0;
    let mut has_break = false;
    for c in text.chars() {
        if c.is_whitespace() {
            len += c.len_utf8();
            has_break |= is_line_break(c);
        } else {
            break;
        }
    }
    (len, has_break)
}

fn opening_quotes_len(text: &str) -> usize {
    let mut len = 0;
    let mut at = 0;
    for c in text.chars() {
        at += c.len_utf8();
        match c {
            '"' | '\'' => len = at,
            '\\' | '(' | '[' | '{' | '<' => {}
            _ => break,
        }
    }
    len
}

fn is_bearer_token_stop(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ')' | '}' | ']' | ';' | '>')
}

fn is_escape_introducer(c: char) -> bool {
    matches!(c, '\x1b' | '\u{90}' | '\u{98}' | '\u{9b}' | '\u{9d}' | '\u{9e}' | '\u{9f}')
}

fn scan_bearer_token_len(text: &str) -> usize {
    let mut at = 0;
    while at < text.len() {
        let rest = &text[at..];
        let Some(c) = rest.chars().next() else { break };
        if at > 0 && is_escape_introducer(c) {
            let mut probe = at;
            while probe < text.len() {
                let Some(next_ch) = text[probe..].chars().next() else { break };
                if !is_escape_introducer(next_ch) {
                    break;
                }
                let (len, kept) = strip_next(&text[probe..]);
                if kept.is_some() || len == 0 {
                    break;
                }
                probe += len;
            }
            if probe > at {
                let continues = text[probe..].chars().next().is_some_and(|ch| {
                    !is_bearer_token_stop(ch)
                        && !(ch == '\\'
                            && text[probe..]
                                .trim_start_matches('\\')
                                .starts_with(['"', '\'', 'n', 'r']))
                });
                if continues {
                    at = probe;
                    continue;
                }
                break;
            }
        }
        if c == '\\' {
            let after_slashes = rest.trim_start_matches('\\');
            if after_slashes.starts_with(['"', '\'', 'n', 'r']) {
                break;
            }
            at = text.len() - after_slashes.len();
            continue;
        }
        if is_bearer_token_stop(c) {
            break;
        }
        at += c.len_utf8();
    }
    at
}

/// Whether `key` at `key_start` is an `ALL_CAPS_ENV=` line starting at column 0
/// (as printed by `env` / `printenv`), where values are emitted raw and
/// unquoted through end of line (including spaces, `&`, `;`, or leading `=`).
fn is_env_dump_assignment(text: &str, key_start: usize, key: &str, eq: &str) -> bool {
    let at_col_zero = key_start == 0 || text.as_bytes()[key_start - 1] == b'\n';
    at_col_zero && eq == "=" && is_upper_env_name(key)
}

fn is_upper_env_name(key: &str) -> bool {
    key.len() >= 3
        && key.bytes().next().is_some_and(|b| b.is_ascii_uppercase())
        && key.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// Detector 4: `SECRET_NAME=value` assignments (env dumps, `set -x`, `.npmrc`,
/// TOML/INI `api_key = "..."`, `--api-key=...`).
fn find_secret_assignments(text: &str, out: &mut Vec<Range<usize>>) {
    static ASSIGN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:^|[\s\x22'(\[{,;>&|?])((?:--)?[A-Za-z0-9_./:-]{2,120})([ \t]*=)").unwrap()
    });
    for cap in ASSIGN.captures_iter(text) {
        let Some(key_m) = cap.get(1) else { continue };
        let Some(eq_m) = cap.get(2) else { continue };
        let key = key_m.as_str();
        if !is_secret_key_name(key) {
            continue;
        }
        let env_line = is_env_dump_assignment(text, key_m.start(), key, eq_m.as_str());
        // Ignore code comparisons (`token == "expected"`, `TOKEN == x`), while
        // still matching an env/exported secret whose value itself starts with
        // `=` (`DATABASE_PASSWORD==temporary-pass`).
        if text[eq_m.end()..].starts_with('=') {
            let value_starts_with_eq = eq_m.as_str() == "="
                && is_upper_env_name(key)
                && text[eq_m.end() + 1..]
                    .bytes()
                    .next()
                    .is_some_and(|b| !b.is_ascii_whitespace() && b != b'=');
            if !value_starts_with_eq {
                continue;
            }
        }
        // Only allow whitespace after `=` when there was whitespace before `=`
        // (`api_key = "val"`). Without leading space (`NPM_TOKEN= npm install`),
        // a space after `=` means an empty env var followed by a command.
        let mut val_start = eq_m.end();
        if eq_m.as_str().len() > 1 {
            while let Some(&b) = text.as_bytes().get(val_start) {
                if matches!(b, b' ' | b'\t') {
                    val_start += 1;
                } else {
                    break;
                }
            }
        }
        if val_start >= text.len() {
            continue;
        }
        let val_has_own_quote = text[val_start..].starts_with(['\'', '"'])
            || text[val_start..].starts_with("$'")
            || text[val_start..].starts_with(r#"\""#)
            || text[val_start..].starts_with(r"\'");
        let outer_quote = (!val_has_own_quote)
            .then(|| {
                key_m
                    .start()
                    .checked_sub(1)
                    .filter(|&i| {
                        matches!(text.as_bytes()[i], b'\'' | b'"') && is_opening_quote(text, i)
                    })
                    .map(|i| text.as_bytes()[i])
            })
            .flatten();
        let (mut redact_start, mut redact_end) = if let Some(q) = outer_quote {
            let end = scan_outer_quoted_end_multiline(text, val_start, q);
            (val_start, end)
        } else if env_line {
            scan_env_line_value(text, val_start)
        } else {
            scan_assignment_value(text, val_start)
        };
        if redact_start >= redact_end {
            continue;
        }
        let mut extra_auth_range: Option<Range<usize>> = None;
        let mut had_auth_scheme = false;
        if is_auth_header(key.trim_start_matches('-')) {
            let raw_val = &text[redact_start..redact_end];
            if outer_quote.is_none() && !env_line && !val_has_own_quote {
                if AUTH_SCHEMES.iter().any(|known| raw_val.eq_ignore_ascii_case(known)) {
                    let ws = text[redact_end..]
                        .bytes()
                        .take_while(|b| matches!(b, b' ' | b'\t'))
                        .count();
                    let mut cred_start = redact_end + ws;
                    let mut is_folded = false;
                    if ws == 0
                        || cred_start >= text.len()
                        || text[cred_start..].starts_with(['\r', '\n'])
                    {
                        // Support folded continuation on the next indented line
                        // (`Authorization=Basic\n  dXNlcjpwYXNz`).
                        let rest = &text[cred_start..];
                        let Some(after_break) = rest
                            .strip_prefix("\r\n")
                            .or_else(|| rest.strip_prefix('\n'))
                            .or_else(|| rest.strip_prefix('\r'))
                        else {
                            continue;
                        };
                        let indent =
                            after_break.bytes().take_while(|b| matches!(b, b' ' | b'\t')).count();
                        if indent == 0 {
                            continue;
                        }
                        cred_start = text.len() - after_break.len() + indent;
                        if cred_start >= text.len() || text[cred_start..].starts_with(['\r', '\n'])
                        {
                            continue;
                        }
                        is_folded = true;
                    }
                    had_auth_scheme = true;
                    let is_multi_param = matches!(
                        raw_val.to_ascii_lowercase().as_str(),
                        "digest"
                            | "oauth"
                            | "aws4-hmac-sha256"
                            | "mac"
                            | "hawk"
                            | "signature"
                            | "vapid"
                    );
                    if is_multi_param {
                        let mut end = scan_unquoted_header_end(text, cred_start);
                        while end > cred_start && matches!(text.as_bytes()[end - 1], b' ' | b'\t') {
                            end -= 1;
                        }
                        redact_start = cred_start;
                        redact_end = end;
                    } else {
                        let (cs, ce) = scan_assignment_value(text, cred_start);
                        if is_folded && looks_like_independent_kv(&text[cs..ce]) {
                            continue;
                        }
                        redact_start = cs;
                        redact_end = ce;
                    }
                } else {
                    // Unlisted auth scheme in an unquoted assignment (e.g.
                    // `Authorization=CustomScheme sample-access-value`): keep
                    // the first word as its own range (so bare copies of a raw
                    // credential are still tracked individually) and redact a
                    // following credential-shaped token as a separate range.
                    let looks_like_scheme = !raw_val.is_empty()
                        && raw_val.len() <= 24
                        && raw_val.as_bytes()[0].is_ascii_alphabetic()
                        && raw_val.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                        && !looks_like_token(raw_val);
                    if looks_like_scheme {
                        let ws = text[redact_end..]
                            .bytes()
                            .take_while(|b| matches!(b, b' ' | b'\t'))
                            .count();
                        let cred_start = redact_end + ws;
                        if ws > 0
                            && cred_start < text.len()
                            && !text[cred_start..].starts_with(['-', '\r', '\n'])
                        {
                            let (cs, ce) = scan_assignment_value(text, cred_start);
                            if cs < ce {
                                let next_val = &text[cs..ce];
                                let quoted = cs > cred_start;
                                let looks_like_kv = next_val.trim_end_matches('=').contains('=');
                                let credential_shaped = quoted
                                    || next_val.len() >= 16
                                    || next_val.ends_with('=')
                                    || next_val.bytes().any(|b| {
                                        b.is_ascii_digit()
                                            || matches!(b, b'-' | b'_' | b'/' | b'+' | b'.')
                                    });
                                if !looks_like_kv
                                    && credential_shaped
                                    && !is_cli_flag_prose_word(next_val)
                                    && !is_benign_value(next_val)
                                    && !is_shell_var_reference(key, next_val)
                                {
                                    extra_auth_range = Some(cs..ce);
                                }
                            }
                        }
                    }
                }
            } else {
                match strip_auth_scheme_prefix(raw_val) {
                    Some(skip) => {
                        had_auth_scheme = skip > 0;
                        redact_start += skip;
                    }
                    None if outer_quote.is_none()
                        && !val_has_own_quote
                        && AUTH_SCHEMES
                            .iter()
                            .any(|known| raw_val.trim().eq_ignore_ascii_case(known)) =>
                    {
                        // Support column-zero uppercase folded assignments
                        // (`AUTHORIZATION=Basic\n  dXNlcjpwYXNz`, including
                        // trailing spaces after the scheme).
                        let ws = text[redact_end..]
                            .bytes()
                            .take_while(|b| matches!(b, b' ' | b'\t'))
                            .count();
                        let rest = &text[redact_end + ws..];
                        let Some(after_break) = rest
                            .strip_prefix("\r\n")
                            .or_else(|| rest.strip_prefix('\n'))
                            .or_else(|| rest.strip_prefix('\r'))
                        else {
                            continue;
                        };
                        let indent =
                            after_break.bytes().take_while(|b| matches!(b, b' ' | b'\t')).count();
                        if indent == 0 {
                            continue;
                        }
                        let cred_start = text.len() - after_break.len() + indent;
                        if cred_start >= text.len() || text[cred_start..].starts_with(['\r', '\n'])
                        {
                            continue;
                        }
                        had_auth_scheme = true;
                        let is_multi_param = matches!(
                            raw_val.trim().to_ascii_lowercase().as_str(),
                            "digest"
                                | "oauth"
                                | "aws4-hmac-sha256"
                                | "mac"
                                | "hawk"
                                | "signature"
                                | "vapid"
                        );
                        if is_multi_param {
                            let mut end = scan_unquoted_header_end(text, cred_start);
                            while end > cred_start
                                && matches!(text.as_bytes()[end - 1], b' ' | b'\t')
                            {
                                end -= 1;
                            }
                            redact_start = cred_start;
                            redact_end = end;
                        } else {
                            let (cs, ce) = scan_assignment_value(text, cred_start);
                            if looks_like_independent_kv(&text[cs..ce]) {
                                continue;
                            }
                            redact_start = cs;
                            redact_end = ce;
                        }
                    }
                    None => continue,
                }
            }
            if redact_start >= redact_end {
                continue;
            }
        }
        let val = &text[redact_start..redact_end];
        if val.trim().is_empty()
            || val.trim() == "…"
            || (!had_auth_scheme && is_benign_value(val))
            || is_shell_var_reference(key, val)
        {
            continue;
        }
        out.push(redact_start..redact_end);
        if let Some(extra) = extra_auth_range {
            out.push(extra);
        }
    }
}

/// Whether `val` looks like an independent `KEY=value` assignment (such as
/// `HOME=/Users/me`) rather than a Base64 credential with trailing `=` padding.
fn looks_like_independent_kv(val: &str) -> bool {
    let Some((lhs, rhs)) = val.split_once('=') else {
        return false;
    };
    lhs.len() >= 2
        && (lhs.as_bytes()[0].is_ascii_alphabetic() || lhs.as_bytes()[0] == b'_')
        && lhs.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !rhs.trim_matches('=').is_empty()
}

/// Scan the value of a column-0 `ALL_CAPS_ENV=...` line (`env` / `printenv`
/// output). Preserves clean single/double/multiline quotes when properly closed,
/// and otherwise redacts the raw unquoted value (including spaces, `&`, `;`,
/// `,`, or an unclosed leading quote like `PASSWORD="orchid`) through EOL.
fn scan_env_line_value(text: &str, start: usize) -> (usize, usize) {
    let eol = text[start..].find(['\r', '\n']).map_or(text.len(), |i| start + i);
    let rest = &text[start..];
    if let Some(&q @ (b'\'' | b'"')) = rest.as_bytes().first() {
        let content_start = start + 1;
        let close = if q == b'\'' {
            scan_outer_quoted_end_multiline(text, content_start, b'\'')
        } else {
            scan_quoted_string_end_multiline(text, content_start, b'"')
        };
        if text.as_bytes().get(close) == Some(&q) {
            let after = text[close + 1..].trim_start_matches([' ', '\t']);
            if after.is_empty() || after.starts_with(['\r', '\n']) {
                return (content_start, close);
            }
        }
        // Unclosed leading quote on an `env` line (e.g. `PASSWORD="orchid\n...`):
        // redact the literal value through EOL without spilling to later lines.
        return (start, eol);
    }
    if rest.starts_with("$'") {
        return scan_assignment_value(text, start);
    }
    let mut end = eol;
    while end > start && matches!(text.as_bytes()[end - 1], b' ' | b'\t') {
        end -= 1;
    }
    (start, end)
}

/// Prose words that follow CLI flags in error messages (`error: --token is
/// required`, `flag --password must be set`) rather than carrying a credential.
fn is_cli_flag_prose_word(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "is" | "was"
            | "are"
            | "were"
            | "must"
            | "should"
            | "can"
            | "cannot"
            | "may"
            | "will"
            | "has"
            | "have"
            | "needs"
            | "need"
            | "requires"
            | "require"
            | "expected"
            | "expects"
            | "missing"
            | "not"
            | "required"
            | "invalid"
            | "expired"
            | "empty"
            | "unset"
            | "given"
            | "provided"
            | "supplied"
            | "passed"
            | "set"
            | "specified"
            | "unsupported"
            | "unknown"
            | "deprecated"
            | "ignored"
            | "failed"
            | "error"
            | "option"
            | "flag"
            | "argument"
            | "arg"
            | "value"
            | "parameter"
            | "param"
            | "file"
            | "path"
            | "from"
            | "for"
            | "of"
            | "to"
            | "in"
            | "on"
            | "with"
            | "without"
            | "or"
            | "and"
            | "as"
            | "by"
            | "at"
            | "takes"
            | "accepts"
            | "allows"
            | "only"
            | "but"
            | "when"
            | "if"
    )
}

/// Curl short options that take no argument and may therefore be grouped before
/// `-u` (e.g. `-sualice:pass`, `-fsSu alice:pass`) without matching flags that
/// take a filename or payload (`-out.txt`, `-duser=1`).
const CURL_NO_ARG_SHORT_FLAGS: &[u8] = b"46BafgGiIjJklLMnNOpqRsSvVZ#";

/// If `arg` is a curl short `-u` flag — either standalone (`-u`, `-ualice:pw`)
/// or grouped after no-argument short options (`-su`, `-sualice:pw`) — return
/// `(value_byte_offset, attached_value)`.
fn curl_short_user_flag(arg: &str) -> Option<(usize, &str)> {
    let rest = arg.strip_prefix('-')?;
    if rest.starts_with('-') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut idx = 0;
    while idx < bytes.len() && CURL_NO_ARG_SHORT_FLAGS.contains(&bytes[idx]) {
        idx += 1;
    }
    if bytes.get(idx) == Some(&b'u') {
        let val_offset = 1 + idx + 1;
        Some((val_offset, &arg[val_offset..]))
    } else {
        None
    }
}

/// Scan the remainder of an already-opened whole-argument quoted shell token
/// (such as Bash xtrace `'-ualice:my secret'` or `'-ualice:a'\''b'`) starting
/// at `val_start` inside `quote` (`'`, `"`, or `$'`).
fn scan_in_quoted_arg(text: &str, val_start: usize, quote: &str) -> (usize, usize) {
    let (closing_q, close) = match quote {
        "'" => (b'\'', scan_outer_quoted_end_multiline(text, val_start, b'\'')),
        "$'" => (b'\'', scan_quoted_string_end_multiline(text, val_start, b'\'')),
        _ => (b'"', scan_quoted_string_end_multiline(text, val_start, b'"')),
    };
    let after_close =
        if text.as_bytes().get(close) == Some(&closing_q) { close + 1 } else { close };
    let word_end = scan_shell_word_tail(text, after_close);
    if word_end > after_close {
        if text.as_bytes().get(word_end - 1) == Some(&closing_q) {
            return (val_start, word_end - 1);
        }
        return (val_start, word_end);
    }
    (val_start, close)
}

/// True when `s` is a whole angle-bracket usage placeholder like `<TOKEN>`
/// or `<USER:PASS>`, and false for a real credential whose username merely
/// starts with `<` (such as `<build>:demo-pass` or `<build>:orchid-7391>`).
fn is_angle_placeholder(s: &str) -> bool {
    s.len() >= 2
        && s.starts_with('<')
        && s.ends_with('>')
        && !s[1..s.len() - 1].contains(['<', '>'])
}

/// True when `s` is a whole square-bracket usage placeholder like `[FILE]` or
/// `[USER:PASS]`, and false for a real credential whose username starts with
/// `[` (such as `[ci]:orchid-7391`).
fn is_bracket_placeholder(s: &str) -> bool {
    s.len() >= 2
        && s.starts_with('[')
        && s.ends_with(']')
        && !s[1..s.len() - 1].contains(['[', ']'])
}

/// True when `arg` can be a separate `curl -u` / `--user` credential argument:
/// excludes usage placeholders (`<USER:PASS>`, `[FILE]`), ordinary flags
/// (`-v`, `--verbose`), and curl's short `--next` (`-:`), while accepting
/// dash-prefixed, angle-prefixed, or bracket-prefixed usernames with a
/// password (`-build:orchid-7391`, `<build>:demo-pass`, `[ci]:orchid-7391`).
fn is_curl_user_value_candidate(arg: &str) -> bool {
    if arg.is_empty()
        || is_angle_placeholder(arg)
        || is_bracket_placeholder(arg)
        || arg.starts_with(['\r', '\n'])
    {
        return false;
    }
    !arg.starts_with('-') || (arg != "-:" && arg.contains(':'))
}

/// Decode simple POSIX shell quoting (`'...'`, `"..."`, `$'...'`) and
/// unquoted backslash escapes (`\ `, `\'`) in a captured argument fragment so
/// bare repeats of the runtime secret value (such as `orchid private` from
/// `orchid\ private` or `'orchid 7391'`) are matched too.
fn unescape_shell_word(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '$' && chars.peek() == Some(&'\'') {
            chars.next();
            while let Some(c) = chars.next() {
                if c == '\'' {
                    break;
                }
                if c == '\\' {
                    match chars.next() {
                        Some('n') => out.push('\n'),
                        Some('r') => out.push('\r'),
                        Some('t') => out.push('\t'),
                        Some(other) => out.push(other),
                        None => break,
                    }
                } else {
                    out.push(c);
                }
            }
        } else if ch == '\'' {
            for c in chars.by_ref() {
                if c == '\'' {
                    break;
                }
                out.push(c);
            }
        } else if ch == '"' {
            while let Some(c) = chars.next() {
                if c == '"' {
                    break;
                }
                if c == '\\' {
                    match chars.next() {
                        Some(escaped @ ('"' | '\\' | '$' | '`')) => out.push(escaped),
                        Some(other) => {
                            out.push('\\');
                            out.push(other);
                        }
                        None => break,
                    }
                } else {
                    out.push(c);
                }
            }
        } else if ch == '\\' {
            if let Some(escaped) = chars.next() {
                if escaped == '\n' {
                    continue;
                }
                if escaped == '\r' {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    continue;
                }
                out.push(escaped);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Scan the end of an unquoted `curl -u` / `--user` credential value starting
/// at `start`. Unlike [`scan_unquoted_assignment_end`], commas, angle
/// brackets, brackets, POSIX line continuations (`\\\n`), and embedded quoted
/// segments (`alice:'orchid 7391'`, `ci:"orchid private"`) stay part of the
/// value while closing tags (`</...`) and shell redirects (`>/tmp/out`) end
/// the value cleanly.
fn scan_unquoted_curl_value_end(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if next == b'\n' {
                i += 2;
                continue;
            }
            if next == b'\r' && bytes.get(i + 2) == Some(&b'\n') {
                i += 3;
                continue;
            }
            if matches!(next, b'n' | b'r' | b'"' | b'\r') {
                break;
            }
            i = advance_escaped_char(text, i);
            continue;
        }
        if text[i..].starts_with("</") {
            break;
        }
        if b == b'>' && i > start {
            let after = &text[i + 1..];
            // Stop before a shell redirect like `>/tmp/out` or `>out.txt`,
            // while keeping `<build>:demo-pass` (`:` after `>`) and
            // `<build>:orchid-7391>` (whitespace/delimiter/EOF after `>`).
            let continues_redirect = !after.is_empty()
                && !after.starts_with(':')
                && !after.starts_with(|c: char| {
                    c.is_whitespace() || matches!(c, ';' | '&' | '|' | ')' | '`' | '\'' | '"')
                });
            if continues_redirect {
                break;
            }
        }
        if text[i..].starts_with("$'") {
            i += 2;
            while i < bytes.len() && !matches!(bytes[i], b'\r' | b'\n') {
                if bytes[i] == b'\\'
                    && i + 1 < bytes.len()
                    && !matches!(bytes[i + 1], b'\r' | b'\n')
                {
                    i = advance_escaped_char(text, i);
                    continue;
                }
                if bytes[i] == b'\'' {
                    i += 1;
                    break;
                }
                i += text[i..].chars().next().unwrap().len_utf8();
            }
            continue;
        }
        let ch = text[i..].chars().next().unwrap();
        if ch.is_whitespace() || matches!(ch, ';' | '&' | '|' | ')' | '`') {
            break;
        }
        if matches!(ch, '\'' | '"') {
            let after = &text[i + 1..];
            let closes_outer = after.is_empty()
                || after.starts_with(|c: char| {
                    c.is_whitespace() || matches!(c, ',' | ';' | '&' | '|' | ')' | '}' | ']' | '>')
                });
            if closes_outer {
                break;
            }
            // Mixed quoting inside a single shell argument (e.g.
            // `alice:'orchid 7391'` or `ci:"orchid private"`): consume through
            // the matching closing quote on the same line.
            let q = b;
            i += 1;
            while i < bytes.len() && !matches!(bytes[i], b'\r' | b'\n') {
                if q == b'"'
                    && bytes[i] == b'\\'
                    && i + 1 < bytes.len()
                    && !matches!(bytes[i + 1], b'\r' | b'\n')
                {
                    i = advance_escaped_char(text, i);
                    continue;
                }
                if bytes[i] == q {
                    i += 1;
                    break;
                }
                i += text[i..].chars().next().unwrap().len_utf8();
            }
            continue;
        }
        i += ch.len_utf8();
    }
    i
}

/// Scan a `curl -u` / `--user` value starting at `val_start` when the flag
/// itself is not wrapped in an outer shell quote.
fn scan_curl_value_span(text: &str, val_start: usize) -> (usize, usize) {
    let rest = &text[val_start..];
    if rest.starts_with("$'") || rest.starts_with(['\'', '"']) {
        return scan_assignment_value(text, val_start);
    }
    (val_start, scan_unquoted_curl_value_end(text, val_start))
}

/// Scan one shell word inside a `curl` command line starting at `start`,
/// advancing across quoted segments (`'...'`, `"..."`, `$'...'`) and backslash
/// escapes on the same line until whitespace or a shell command separator
/// (`;`, `&`, `|`, `` ` ``, `)`).
fn scan_curl_word_end(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let mut pos = start;
    while pos < bytes.len() {
        let b = bytes[pos];
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|' | b')' | b'`') {
            break;
        }
        if b == b'\\' && pos + 1 < bytes.len() {
            if bytes[pos + 1] == b'\n' {
                pos += 2;
                continue;
            }
            if bytes[pos + 1] == b'\r' && bytes.get(pos + 2) == Some(&b'\n') {
                pos += 3;
                continue;
            }
            if bytes[pos + 1] == b'\r' {
                break;
            }
            pos = advance_escaped_char(text, pos);
            continue;
        }
        if text[pos..].starts_with("$'") {
            pos += 2;
            while pos < bytes.len() && !matches!(bytes[pos], b'\r' | b'\n') {
                if bytes[pos] == b'\\'
                    && pos + 1 < bytes.len()
                    && !matches!(bytes[pos + 1], b'\r' | b'\n')
                {
                    pos = advance_escaped_char(text, pos);
                    continue;
                }
                if bytes[pos] == b'\'' {
                    pos += 1;
                    break;
                }
                pos += text[pos..].chars().next().unwrap().len_utf8();
            }
            continue;
        }
        if b == b'\'' {
            let after = &text[pos + 1..];
            if pos > start
                && (after.is_empty()
                    || after.starts_with(|c: char| {
                        c.is_whitespace()
                            || matches!(c, ',' | ';' | '&' | '|' | ')' | '}' | ']' | '>')
                    }))
            {
                break;
            }
            pos += 1;
            while pos < bytes.len() && !matches!(bytes[pos], b'\r' | b'\n') {
                if bytes[pos] == b'\'' {
                    pos += 1;
                    break;
                }
                pos += 1;
            }
            continue;
        }
        if b == b'"' {
            let after = &text[pos + 1..];
            if pos > start
                && (after.is_empty()
                    || after.starts_with(|c: char| {
                        c.is_whitespace()
                            || matches!(c, ',' | ';' | '&' | '|' | ')' | '}' | ']' | '>')
                    }))
            {
                break;
            }
            pos += 1;
            while pos < bytes.len() && !matches!(bytes[pos], b'\r' | b'\n') {
                if bytes[pos] == b'\\'
                    && pos + 1 < bytes.len()
                    && !matches!(bytes[pos + 1], b'\r' | b'\n')
                {
                    pos = advance_escaped_char(text, pos);
                    continue;
                }
                if bytes[pos] == b'"' {
                    pos += 1;
                    break;
                }
                pos += text[pos..].chars().next().unwrap().len_utf8();
            }
            continue;
        }
        pos += text[pos..].chars().next().unwrap().len_utf8();
    }
    pos
}

/// True when `flag` is a `curl` option that consumes the following argv element
/// as its non-`-u` value (e.g. `--data '-upload report'`), so a quoted payload
/// starting with `-u` is not mistaken for a credential option.
fn curl_option_takes_separate_value(flag: &str) -> bool {
    if let Some(long) = flag.strip_prefix("--") {
        if long.contains('=') {
            return false;
        }
        return matches!(
            long,
            "data"
                | "data-ascii"
                | "data-binary"
                | "data-raw"
                | "data-urlencode"
                | "json"
                | "header"
                | "form"
                | "form-string"
                | "request"
                | "output"
                | "user-agent"
                | "referer"
                | "cookie"
                | "cookie-jar"
                | "upload-file"
                | "config"
                | "write-out"
                | "max-time"
                | "connect-timeout"
                | "proxy"
                | "proxy-user"
                | "url"
                | "resolve"
                | "connect-to"
                | "cert"
                | "key"
                | "cacert"
                | "dump-header"
                | "range"
                | "interface"
                | "retry"
                | "retry-delay"
                | "retry-max-time"
                | "oauth2-bearer"
                | "aws-sigv4"
                | "unix-socket"
                | "abstract-unix-socket"
        );
    }
    let Some(rest) = flag.strip_prefix('-') else {
        return false;
    };
    let bytes = rest.as_bytes();
    let mut idx = 0;
    while idx < bytes.len() && CURL_NO_ARG_SHORT_FLAGS.contains(&bytes[idx]) {
        idx += 1;
    }
    idx + 1 == bytes.len()
        && matches!(
            bytes[idx],
            b'A' | b'b'
                | b'c'
                | b'C'
                | b'd'
                | b'D'
                | b'e'
                | b'E'
                | b'F'
                | b'H'
                | b'K'
                | b'm'
                | b'o'
                | b'Q'
                | b'r'
                | b't'
                | b'T'
                | b'U'
                | b'w'
                | b'x'
                | b'X'
                | b'y'
                | b'Y'
                | b'z'
        )
}

/// Detector 4b: space-separated credentials in `set -x` / CLI command traces:
/// - `--<secret-flag> <value>` (`+ some-cli --token demo-token-12345`)
/// - `npm config set <secret-key> <value>` / `:_authToken <value>`
/// - `curl ... -u <user:pass>` / `curl ... --user <user:pass>`
/// - `docker|podman|helm|oras|skopeo|gh ... login ... -p <pw>`
/// - `mysql -p<pw>` and the like ([`find_short_password_options`])
fn find_cli_flag_secrets(text: &str, out: &mut Vec<Range<usize>>) {
    // 1. `--<secret-flag> <value>` and `.npmrc` `:_authToken <value>` / `:_auth <value>` / `:_password <value>`.
    static CLI_SECRET: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?:^|[\s'(\[{;|&])(?:--([A-Za-z][A-Za-z0-9_-]{1,63})|[^\s'&;|]*:_(?:authToken|auth|password))[ \t]+",
        )
        .unwrap()
    });
    for cap in CLI_SECRET.captures_iter(text) {
        let Some(full_m) = cap.get(0) else { continue };
        let key = match cap.get(1) {
            Some(flag_m) => {
                let flag = flag_m.as_str();
                if !is_secret_key_name(flag) {
                    continue;
                }
                flag
            }
            None => "_authToken",
        };
        let val_start = full_m.end();
        if val_start >= text.len() {
            continue;
        }
        // Skip another flag (`--verbose`), usage placeholder (`<TOKEN>`, `[FILE]`), or EOL.
        if text[val_start..].starts_with(['-', '<', '[', '\r', '\n']) {
            continue;
        }
        let (redact_start, redact_end) = scan_assignment_value(text, val_start);
        if redact_start >= redact_end {
            continue;
        }
        let val = &text[redact_start..redact_end];
        let quoted = redact_start > val_start;
        if is_benign_value(val)
            || is_shell_var_reference(key, val)
            || (!quoted && is_cli_flag_prose_word(val))
        {
            continue;
        }
        out.push(redact_start..redact_end);
    }

    // 2. Container/registry `login -p`.
    static LOGIN_PASS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?m)(?:^|[;&|]\s*|[+>]+\s*)(?:\S*/)?(?:docker|podman|helm|oras|skopeo|gh)\b[^\r\n]*?\blogin\b[^\r\n]*?\s-p[ \t]*",
        )
        .unwrap()
    });
    for m in LOGIN_PASS.find_iter(text) {
        let val_start = m.end();
        let rest = &text[val_start..];
        // `-p-secret` gives one all the same.
        let is_option = rest.starts_with('-') && !m.as_str().ends_with('p');
        if is_option || rest.is_empty() || rest.starts_with(['<', '\r', '\n']) {
            continue;
        }
        let (redact_start, redact_end) = scan_assignment_value(text, val_start);
        if redact_start < redact_end && !is_benign_value(&text[redact_start..redact_end]) {
            out.push(redact_start..redact_end);
        }
    }

    find_short_password_options(text, out);
}

/// A command that is known to take a password by a short option.
struct TakesPassword {
    /// What each name of it has in it.
    called: &'static [&'static str],
    command: Regex,
    option: &'static str,
    apart: Apart,
}

/// Whether the password can also be the next argument.
#[derive(PartialEq)]
enum Apart {
    /// `-p name` asks for the password, and names a database.
    Never,
    /// Without one it is asked for.
    UnlessOption,
    Always,
}

fn find_short_password_options(text: &str, out: &mut Vec<Range<usize>>) {
    static COMMANDS: LazyLock<[TakesPassword; 4]> = LazyLock::new(|| {
        let named = |name: &str| {
            let before = r#"(?:^|[\s;&|(`'"/\\=])"#;
            Regex::new(&format!(r#"{before}((?:{name})(?:\.exe)?)['"]?(?:[ \t]|\\\r?\n)"#)).unwrap()
        };
        let takes = |called, name: &str, option, apart| TakesPassword {
            called,
            command: named(name),
            option,
            apart,
        };
        let mysql = "mysql(?:dump|admin|import|check|show|slap|pump)?|mariadb(?:-[a-z]+)?";
        let mongo = "mongo(?:sh|dump|restore|export|import|stat|top|files)?";
        [
            takes(&["mysql", "mariadb"], mysql, "-p", Apart::Never),
            takes(&["mongo"], mongo, "-p", Apart::UnlessOption),
            takes(&["redis-cli"], "redis-cli", "-a", Apart::Always),
            takes(&["sshpass"], "sshpass", "-p", Apart::Always),
        ]
    });
    for takes in COMMANDS.iter() {
        takes.find_passwords(text, 0, out);
    }
}

impl TakesPassword {
    /// How many commands within the arguments of others are read.
    const DEEPEST: usize = 4;

    fn find_passwords(&self, text: &str, depth: usize, out: &mut Vec<Range<usize>>) {
        if !self.called.iter().any(|name| text.contains(name)) {
            return;
        }
        let mut place = ShellPlace::new(text);
        let names: Vec<_> = self
            .command
            .captures_iter(text)
            .filter_map(|found| found.get(1))
            .map(|name| {
                place.advance_to(name.start());
                (name, place.quote, place.in_backticks, &text[place.command..name.start()])
            })
            .collect();
        place.advance_to(text.len());
        let closes = &place.closes;
        // So that text made for it cannot take long. Each is read this far in any case.
        const AT_LEAST: usize = 4096;
        let mut left = text.len().saturating_mul(16);
        for (name, quote, in_backticks, before) in &names {
            // `mysql` is a database too: `mysql -e 'select * from mysql where …'`.
            if (quote.is_some() || depth > 0) && Self::is_name_in_sql(before, &text[name.end()..]) {
                continue;
            }
            let (quote, in_backticks) = (*quote, *in_backticks);
            let mut shell = ShellArgs { text, at: name.end(), quote, in_backticks, closes };
            shell.leave_name();
            let mut is_next_read = false;
            while !is_next_read && let Some(arg) = shell.next_arg() {
                left = left.saturating_sub(arg.said.len() + 1);
                if left == 0 && shell.at - name.end() > AT_LEAST {
                    break;
                }
                // Each name has its own turn, also one in an argument of another. What
                // follows one that is not in quotes is read then.
                let starts = arg.said.first().map_or(shell.at, |(first, _)| first.start);
                let next = names.partition_point(|(other, ..)| other.start() < starts);
                let is_next = |(at, _): &(Range<usize>, char)| {
                    names.get(next).is_some_and(|(other, ..)| other.start() == at.start)
                };
                is_next_read = arg.quotes.is_empty() && arg.said.iter().any(is_next);
                let said = arg.said();
                // Only among its own: the command it runs comes after them.
                if name.as_str().starts_with("sshpass") {
                    if !said.starts_with('-') {
                        break;
                    }
                    if matches!(said.as_str(), "-P" | "-f" | "-d") {
                        shell.next_value();
                        continue;
                    }
                }
                let Some(joined) = said.strip_prefix(self.option) else {
                    continue;
                };
                let next;
                let (value, given) = if !joined.is_empty() {
                    (&arg, self.option.len())
                } else if self.apart == Apart::Never {
                    continue;
                } else {
                    let here = shell;
                    let is_one = |next: &ShellArg| {
                        self.apart == Apart::Always || !next.said().starts_with('-')
                    };
                    match shell.next_value().filter(is_one) {
                        Some(one) => next = one,
                        None => {
                            shell = here;
                            continue;
                        }
                    }
                    (&next, 0)
                };
                let Some(range) = value.range_from(given) else {
                    continue;
                };
                let password = &text[range.clone()];
                if !password.trim_matches([',', '.', ':']).is_empty()
                    && !value.said[given..].iter().all(|(_, c)| *c == ShellArg::SUBSTITUTION)
                    && !is_benign_value(password)
                    && !is_angle_placeholder(password)
                    // The shell around it reads those in `"mysql -p'$PASSWORD'"`.
                    && ((quote != Some('"') && value.is_literal(given, text))
                        || !is_shell_var_reference("-p", password))
                    && !Self::is_option_of_another(password, before)
                {
                    out.push(range);
                }
            }
        }
        // What is given to another shell, as in `ssh box 'mysql -p'\\''…'\\'''`, is read as
        // that one gets it.
        let has_more = |text: &str| text.contains(['\\', '\n']);
        if depth == Self::DEEPEST || !has_more(text) {
            return;
        }
        let mut parts = vec![(0, text.len())];
        while let Some((from, to)) = parts.pop() {
            let mut shell = ShellArgs { text, at: from, quote: None, in_backticks: false, closes };
            while shell.at < to {
                let Some(arg) = shell.next_arg() else {
                    shell.at += shell.rest().chars().next().map_or(1, char::len_utf8);
                    continue;
                };
                // One without a second one begins nothing (`a 6" screen`).
                if arg.end == shell.at && shell.rest().starts_with(['"', '\'']) {
                    shell.at += 1;
                }
                let is_part = |(_, c): &&(Range<usize>, char)| *c == ShellArg::SUBSTITUTION;
                parts.extend(arg.said.iter().filter(is_part).map(|(at, _)| (at.start + 1, at.end)));
                let said = arg.said();
                if arg.quotes.is_empty()
                    || !has_more(&text[arg.start..arg.end])
                    || !self.command.is_match(&said)
                {
                    continue;
                }
                let mut found = Vec::new();
                self.find_passwords(&said, depth + 1, &mut found);
                let starts: Vec<usize> = said.char_indices().map(|(at, _)| at).collect();
                out.extend(found.into_iter().map(|it| {
                    let first = starts.partition_point(|at| *at < it.start);
                    let after = starts.partition_point(|at| *at < it.end);
                    arg.said[first].0.start..arg.said[after - 1].0.end
                }));
            }
        }
    }

    /// What looks like the option can be that of another command, to which this one is
    /// a name or a folder: `docker run --name mysql -p3306:3306`,
    /// `cc -L /usr/lib/mysql -pthread`.
    fn is_option_of_another(value: &str, before: &str) -> bool {
        let is_port = |b: u8| b.is_ascii_digit() || b":.-".contains(&b);
        if value == "thread" {
            let folder = ["-L", "-I", "-i", "-l"];
            before.split_whitespace().any(|arg| folder.iter().any(|option| arg.starts_with(option)))
        } else if value.contains(':') && value.bytes().all(is_port) {
            before.split_whitespace().any(|arg| matches!(arg, "run" | "create"))
        } else {
            false
        }
    }

    /// Whether what is around a name says that it is one of a table or a database, in a
    /// query.
    fn is_name_in_sql(before: &str, after: &str) -> bool {
        const QUERIES: [&str; 9] =
            ["select", "insert", "delete", "replace", "create", "drop", "alter", "show", "explain"];
        const NAMED: [&str; 6] = ["from", "join", "into", "table", "database", "schema"];
        let is_in = |words: &[&str], word: Option<&str>| {
            word.is_some_and(|word| words.iter().any(|it| it.eq_ignore_ascii_case(word)))
        };
        let after = after.trim_start_matches(['"', '\'', ' ', '\t']);
        let mut words = before.split_whitespace();
        let (first, last) = (words.next(), words.next_back());
        let after_comment = after
            .strip_prefix("/*")
            .and_then(|comment| comment.split_once("*/"))
            .map_or(after, |(_, after)| after);
        // A script can have that name too, unlike the other ones with what they are given.
        let is_update = is_in(&["update"], first)
            && last.is_none()
            && after_comment
                .split_whitespace()
                .take(3)
                .take_while(|word| !word.contains(['-', ';', '&', '|']))
                .any(|word| is_in(&["set"], Some(word)));
        (is_update || (is_in(&QUERIES, first) && is_in(&NAMED, last))) && !after.starts_with('-')
    }
}

/// How long the `\` and the end of the line are that `rest` begins with, if it does: a
/// shell command goes on after them.
fn shell_continuation(rest: &str) -> Option<usize> {
    ["\\\n", "\\\r\n"].iter().find(|it| rest.starts_with(**it)).map(|it| it.len())
}

/// A place in text that has shell commands in it somewhere, such as a log.
struct ShellPlace<'a> {
    text: &'a str,
    at: usize,
    /// The quote that is around it, as in `ssh box "mysql …"`.
    quote: Option<char>,
    /// Where each `$(` around it is, and the quote around that: it has its own inside.
    /// Other parentheses in one have no place here.
    around: Vec<(Option<usize>, Option<char>)>,
    in_backticks: bool,
    /// Where the command it is in begins.
    command: usize,
    /// And the word.
    word: usize,
    /// Where each `$(` so far ends, if it does on its line.
    closes: HashMap<usize, usize>,
}

impl<'a> ShellPlace<'a> {
    fn new(text: &'a str) -> Self {
        ShellPlace {
            text,
            at: 0,
            quote: None,
            around: Vec::new(),
            in_backticks: false,
            command: 0,
            word: 0,
            closes: HashMap::new(),
        }
    }

    fn advance_to(&mut self, to: usize) {
        while self.at < to {
            let rest = &self.text[self.at..];
            let mut chars = rest.chars();
            let Some(c) = chars.next() else {
                return;
            };
            if c == '\\' && self.quote != Some('\'') {
                let skipped = shell_continuation(rest)
                    .unwrap_or_else(|| 1 + chars.next().map_or(0, char::len_utf8));
                self.at = to.min(self.at + skipped);
                continue;
            }
            // Also in single quotes, which can be around what another shell is given.
            if rest.starts_with("$(") {
                self.around.push((Some(self.at), self.quote.take()));
                self.at += 2;
                (self.command, self.word) = (self.at, self.at);
                continue;
            }
            // Not the one in `don't`, but that in `-p'…'` and `name='…'`.
            let word = &self.text[self.word..self.at];
            let is_in_word = c == '\''
                && word.ends_with(|c: char| c.is_alphanumeric())
                && !word.starts_with('-')
                && !word.contains('=');
            self.at += c.len_utf8();
            match c {
                '\r' | '\n' => {
                    (self.quote, self.in_backticks) = (None, false);
                    self.around.clear();
                }
                '"' | '\'' if self.quote == Some(c) => {
                    self.quote = None;
                    continue;
                }
                '"' | '\'' if self.quote.is_none() && !is_in_word => self.quote = Some(c),
                ')' if self.quote.is_none() => {
                    if let Some((from, quote)) = self.around.pop() {
                        self.quote = quote;
                        self.closes.extend(from.map(|from| (from, self.at)));
                    }
                    continue;
                }
                '(' if self.quote.is_none() && !self.around.is_empty() => {
                    self.around.push((None, None));
                }
                '`' => self.in_backticks = !self.in_backticks,
                ' ' | '\t' => {
                    self.word = self.at;
                    continue;
                }
                ';' | '&' | '|' | '(' => {}
                _ => continue,
            }
            (self.command, self.word) = (self.at, self.at);
        }
    }
}

/// An argument of a shell command.
#[derive(Default)]
struct ShellArg {
    /// What it says, each character with where it is in the text.
    said: Vec<(Range<usize>, char)>,
    start: usize,
    end: usize,
    /// The parts of it in quotes, with those.
    quotes: Vec<Range<usize>>,
    /// Whether it is what an option before it is given.
    is_value: bool,
}

impl ShellArg {
    /// What stands for a whole `$(…)` or `` `…` `` in what it says.
    const SUBSTITUTION: char = '\0';

    fn said(&self) -> String {
        self.said.iter().map(|(_, c)| *c).collect()
    }

    /// Whether a `'` after it is the one in `don't`, and not that in `-p'…'`, `name='…'`.
    fn is_word(&self) -> bool {
        !self.is_value
            && self.quotes.is_empty()
            && self.said.last().is_some_and(|(_, c)| c.is_alphanumeric())
            && self.said[0].1 != '-'
            && !self.said.iter().any(|(_, c)| *c == '=')
    }

    /// Whether a part of it from a character on is in `'…'`, where a shell reads no
    /// variables.
    fn is_literal(&self, given: usize, text: &str) -> bool {
        self.said.get(given).is_some_and(|(at, _)| {
            self.quotes.iter().any(|it| it.end > at.start && text[it.clone()].starts_with('\''))
        })
    }

    /// Where what it says from a character on is. Within its quotes if those are around
    /// all of that, and otherwise with them, so that none is left without the other.
    fn range_from(&self, given: usize) -> Option<Range<usize>> {
        let mut range = self.said.get(given)?.0.start..self.said.last()?.0.end;
        let quotes =
            || self.quotes.iter().filter(|it| it.start <= range.end && it.end > range.start);
        let (first, last) = (quotes().next().cloned(), quotes().next_back().cloned());
        if let (Some(first), Some(last)) = (first, last)
            && !(first == last && first.start < range.start && range.end <= first.end)
        {
            range = range.start.min(first.start)..range.end.max(last.end);
        }
        Some(range)
    }
}

/// Reads the arguments of a shell command in text, from `at` on.
#[derive(Clone, Copy)]
struct ShellArgs<'a> {
    text: &'a str,
    at: usize,
    /// As [`ShellPlace`] has them.
    quote: Option<char>,
    in_backticks: bool,
    closes: &'a HashMap<usize, usize>,
}

impl<'a> ShellArgs<'a> {
    fn rest(&self) -> &'a str {
        &self.text[self.at..]
    }

    /// Go on after the quote that is around the command's name alone.
    fn leave_name(&mut self) {
        if let Some(quote @ ('"' | '\'')) = self.rest().chars().next() {
            self.at += 1;
            self.quote = self.quote.filter(|around| *around != quote);
        }
    }

    /// Whether the command ends at `at`.
    fn ends(&self) -> bool {
        let rest = self.rest();
        rest.starts_with([';', '&', '|', ')', '\r', '\n'])
            || (rest.starts_with('`') && (self.in_backticks || self.substitution(self.at).is_none()))
            || self.quote.is_some_and(|quote| rest.starts_with(quote))
            // The end of a line in text that is written as JSON.
            || (self.quote == Some('"') && ["\\n", "\\r"].iter().any(|it| rest.starts_with(it)))
            || rest.is_empty()
    }

    /// The next argument, or `None` if the command ends before one.
    fn next_arg(&mut self) -> Option<ShellArg> {
        self.read(false)
    }

    /// The same for what the option before it is given: a `'` in a word is a quote there.
    fn next_value(&mut self) -> Option<ShellArg> {
        self.read(true)
    }

    fn read(&mut self, is_value: bool) -> Option<ShellArg> {
        loop {
            let rest = self.rest();
            self.at += match rest.chars().next()? {
                ' ' | '\t' => 1,
                '\\' if let Some(skipped) = shell_continuation(rest) => skipped,
                // Where what it prints goes, or what it reads comes from.
                '>' if rest[1..].starts_with(['&', '|']) => 2,
                '>' => 1,
                '<' if Self::placeholder(rest).is_none() => 1,
                '&' if rest.starts_with("&>") => 2,
                _ if self.ends() => return None,
                _ => break,
            };
        }
        let mut arg = ShellArg { start: self.at, is_value, ..Default::default() };
        loop {
            arg.end = self.at;
            let (from, rest) = (self.at, self.rest());
            let mut chars = rest.chars();
            let Some(c) = chars.next().filter(|c| !matches!(c, ' ' | '\t' | '>')) else {
                break;
            };
            let next = chars.next();
            let is_option = arg.said.len() == 2 && arg.said[0].1 == '-';
            // One that ends nothing here, as it begins what an option is given: another on
            // the line has no second one. `'\''` is a quote for another shell, read later.
            let is_for_another = rest.starts_with(r"'\''");
            if is_option
                && self.quote == Some(c)
                && !is_for_another
                && next.is_some_and(Self::is_in_word)
            {
                self.quote = None;
            }
            if let Some(skipped) = shell_continuation(rest) {
                self.at += skipped;
                continue;
            }
            if self.ends() {
                break;
            }
            match c {
                '<' => {
                    let Some(len) = Self::placeholder(rest) else {
                        break;
                    };
                    let each = rest[..len].char_indices();
                    arg.said.extend(each.map(|(i, c)| (from + i..from + i + c.len_utf8(), c)));
                    self.at += len;
                }
                // `$'…'`
                '$' if matches!(next, Some('"' | '\'')) => self.at += 1,
                '$' | '`' if let Some(end) = self.substitution(from) => {
                    arg.said.push((from..end, ShellArg::SUBSTITUTION));
                    self.at = end;
                }
                '\'' if arg.is_word() => {
                    self.at += 1;
                    arg.said.push((from..self.at, c));
                }
                '"' | '\'' => {
                    if !self.take_quoted(&mut arg, c, 1) {
                        break;
                    }
                }
                '\\' if next == Some('"') && self.quote == Some('"') => {
                    if !self.take_quoted(&mut arg, '"', 2) {
                        break;
                    }
                }
                '\\' => {
                    let len = 1 + next.map_or(0, char::len_utf8);
                    arg.said.push((from..from + len, next.unwrap_or(c)));
                    self.at += len;
                }
                _ => {
                    self.at += c.len_utf8();
                    arg.said.push((from..self.at, c));
                }
            }
        }
        Some(arg)
    }

    /// Whether a quote before it begins something, and does not end what is before that.
    fn is_in_word(c: char) -> bool {
        !c.is_whitespace() && !"\"',;&|)]}".contains(c)
    }

    /// Take what is between two quotes, each of `mark` bytes (`\"` within others), at
    /// `at`. `false` if there is no second one and it ends the command. What an option is
    /// given, or a whole argument, can have several lines.
    fn take_quoted(&mut self, arg: &mut ShellArg, quote: char, mark: usize) -> bool {
        let close = &self.rest()[..mark];
        let before = arg.said.len();
        let mut at = self.at + mark;
        let mut last_line = at;
        let begins = before == 0 || (before == 2 && arg.said[0].1 == '-');
        let is_given = begins || arg.is_value || arg.said[0].1 == '-' || !arg.quotes.is_empty();
        if is_given && self.quote.is_none() {
            let end = scan_outer_quoted_end_multiline(self.text, at, quote as u8);
            // Not the one that begins something on another line, or is in a word there.
            let after = self.text[end..].strip_prefix(quote);
            if after.is_some_and(|after| !after.starts_with(char::is_alphanumeric)) {
                last_line = end;
            }
        }
        let is_closed = loop {
            let rest = &self.text[at..];
            let is_over = |c: &char| matches!(c, '\r' | '\n') && at >= last_line;
            let Some(c) = rest.chars().next().filter(|c| !is_over(c)) else {
                break false;
            };
            if rest.starts_with(close) {
                break true;
            }
            if self.quote == Some(c) {
                break false;
            }
            // It has quotes of its own.
            if quote == '"'
                && let Some(end) = self.closes.get(&at)
            {
                arg.said.push((at..*end, ShellArg::SUBSTITUTION));
                at = *end;
                continue;
            }
            let escaped = rest[c.len_utf8()..].chars().next();
            let escaped = escaped.filter(|next| {
                c == '\\' && quote == '"' && mark == 1 && matches!(next, '"' | '\\' | '$' | '`')
            });
            let len = c.len_utf8() + escaped.map_or(0, char::len_utf8);
            arg.said.push((at..at + len, escaped.unwrap_or(c)));
            at += len;
        };
        // Without a second one it is the end of what is around the command, unless the
        // text was cut off in what an option is given. In a word, that is one word.
        if !is_closed && !begins {
            if !is_given || !self.text[self.at + mark..].starts_with(Self::is_in_word) {
                arg.said.truncate(before);
                return false;
            }
            if let Some(word) = arg.said[before..].iter().position(|(_, c)| c.is_whitespace()) {
                at = arg.said[before + word].0.start;
                arg.said.truncate(before + word);
            }
        }
        let from = self.at;
        self.at = at + if is_closed { mark } else { 0 };
        arg.quotes.push(from..self.at);
        true
    }

    /// How long the `<name>` is that `rest` begins with.
    fn placeholder(rest: &str) -> Option<usize> {
        let end = rest.find(|c: char| c == '>' || c.is_whitespace())?;
        let whole = rest[end..].starts_with('>').then(|| &rest[..end + 1])?;
        is_angle_placeholder(whole).then_some(whole.len())
    }

    /// Where the `$(…)` or `` `…` `` ends that begins at `from`, if it does on its line.
    fn substitution(&self, from: usize) -> Option<usize> {
        let Some(inner) = self.text[from..].strip_prefix('`') else {
            return self.closes.get(&from).copied();
        };
        let end = inner.find(['`', '\r', '\n'])?;
        inner[end..].starts_with('`').then_some(from + end + 2)
    }
}

/// Detector 4c: `curl -u`/`--user` credentials in `set -x` / CLI command
/// traces, including wrapped invocations (`env curl`, `FOO=1 curl`, `sudo curl`,
/// `timeout 30 curl`, `$(curl ...)`), grouped short options (`-sualice:pass`),
/// whole-argument quoting (`'-ualice:my pass'`), and multiple `--next` transfers.
fn find_curl_user_secrets(text: &str, out: &mut Vec<Range<usize>>) {
    static CURL_CMD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?m)(?:^|[;&|(`]\s*|[+>]+\s*)(?:(?:[A-Za-z_][A-Za-z0-9_]*=(?:'[^'\r\n]*'|"[^"\r\n]*"|[^\s;&|)\r\n]*)|(?:\S*/)?(?:env|command|exec|time|nohup|nice|sudo|timeout|stdbuf|ionice|xargs)(?:[ \t]+(?:(?:-(?:u|C|g|n|k|s|p)|--(?:user|group|host|chdir|unset|split-string|signal|kill-after|adjustment|class|classdata|input|output|error|prompt|role|type|other-user|close-from|max-args|max-lines|max-procs|delimiter))[ \t]+[^\s;&|)\r\n]+|-[^\s;&|)\r\n]+|[0-9]+(?:\.[0-9]+)?[smhd]?))*)[ \t]+)*(?:\S*/)?curl\b"#,
        )
        .unwrap()
    });
    let mut scanned_until = 0usize;
    let bytes = text.as_bytes();
    for m in CURL_CMD.find_iter(text) {
        if m.start() < scanned_until {
            continue;
        }
        let mut pos = m.end();
        let mut expect_user_value = false;
        let mut skip_next_arg = false;
        while pos < bytes.len() {
            loop {
                while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
                    pos += 1;
                }
                // Consume POSIX shell line continuations (`\\\n` / `\\\r\n`) so
                // multiline `curl -u \\\n alice:pass` keeps its pending option.
                if bytes.get(pos) == Some(&b'\\') {
                    if bytes.get(pos + 1) == Some(&b'\n') {
                        pos += 2;
                        continue;
                    }
                    if bytes.get(pos + 1) == Some(&b'\r') && bytes.get(pos + 2) == Some(&b'\n') {
                        pos += 3;
                        continue;
                    }
                }
                break;
            }
            if pos >= bytes.len()
                || matches!(bytes[pos], b'\r' | b'\n' | b';' | b'&' | b'|' | b')' | b'`')
            {
                break;
            }
            let word_start = pos;
            let word_end = scan_curl_word_end(text, word_start);
            if word_end == word_start {
                break;
            }
            pos = word_end;
            let word = &text[word_start..word_end];

            if expect_user_value {
                expect_user_value = false;
                if is_curl_user_value_candidate(word) {
                    let (redact_start, redact_end) = scan_curl_value_span(text, word_start);
                    if redact_start < redact_end
                        && !is_benign_value(&text[redact_start..redact_end])
                    {
                        out.push(redact_start..redact_end);
                    }
                    pos = pos.max(redact_end);
                }
                continue;
            }

            if skip_next_arg {
                skip_next_arg = false;
                continue;
            }

            if word == "--" {
                break;
            }

            let (outer_quote, flag_start, closing_q) = if word.starts_with("$'") {
                (Some("$'"), word_start + 2, Some(b'\''))
            } else if word.starts_with('\'') {
                (Some("'"), word_start + 1, Some(b'\''))
            } else if word.starts_with('"') {
                (Some("\""), word_start + 1, Some(b'"'))
            } else {
                (None, word_start, None)
            };

            let flag_end = match closing_q {
                Some(q) if word_end > flag_start && bytes[word_end - 1] == q => word_end - 1,
                _ => word_end,
            };
            let flag_text = &text[flag_start..flag_end];

            if flag_text == "--user" {
                expect_user_value = true;
                continue;
            }
            if let Some(attached) = flag_text.strip_prefix("--user=") {
                if !attached.is_empty() && !is_angle_placeholder(attached) {
                    let val_start = flag_start + "--user=".len();
                    let (redact_start, redact_end) = match outer_quote {
                        Some(q) => scan_in_quoted_arg(text, val_start, q),
                        None => scan_curl_value_span(text, val_start),
                    };
                    if redact_start < redact_end
                        && !is_benign_value(&text[redact_start..redact_end])
                    {
                        out.push(redact_start..redact_end);
                    }
                    if redact_end > pos {
                        pos = redact_end;
                        if let Some(q) = closing_q
                            && bytes.get(pos) == Some(&q)
                        {
                            pos += 1;
                        }
                    }
                }
                continue;
            }
            if let Some((val_offset, attached)) = curl_short_user_flag(flag_text) {
                if attached.is_empty() {
                    expect_user_value = true;
                } else if !is_angle_placeholder(attached) {
                    let val_start = flag_start + val_offset;
                    let (redact_start, redact_end) = match outer_quote {
                        Some(q) => scan_in_quoted_arg(text, val_start, q),
                        None => scan_curl_value_span(text, val_start),
                    };
                    if redact_start < redact_end
                        && !is_benign_value(&text[redact_start..redact_end])
                    {
                        out.push(redact_start..redact_end);
                    }
                    if redact_end > pos {
                        pos = redact_end;
                        if let Some(q) = closing_q
                            && bytes.get(pos) == Some(&q)
                        {
                            pos += 1;
                        }
                    }
                }
                continue;
            }

            if curl_option_takes_separate_value(flag_text) {
                skip_next_arg = true;
            }
        }
        scanned_until = scanned_until.max(pos);
    }
}

/// Scan the value span of an assignment starting at `start` (after `=`).
/// Returns `(redact_start, redact_end)` keeping outer quotes (`'…'`, `"…"`,
/// `$'…'`) when cleanly quoted, and continuing across adjacent POSIX shell
/// word segments (`'a'\''b'`, `foo\ bar`).
fn scan_assignment_value(text: &str, start: usize) -> (usize, usize) {
    let rest = &text[start..];
    if rest.starts_with("$'") {
        let content_start = start + 2;
        let close = scan_quoted_string_end_multiline(text, content_start, b'\'');
        let after_close =
            if text.as_bytes().get(close) == Some(&b'\'') { close + 1 } else { close };
        let word_end = scan_shell_word_tail(text, after_close);
        if word_end > after_close {
            return (start, word_end);
        }
        return (content_start, close);
    }
    if let Some(&q @ (b'\'' | b'"')) = rest.as_bytes().first() {
        let content_start = start + 1;
        let close = if q == b'\'' {
            scan_outer_quoted_end_multiline(text, content_start, b'\'')
        } else {
            scan_quoted_string_end_multiline(text, content_start, b'"')
        };
        let after_close = if text.as_bytes().get(close) == Some(&q) { close + 1 } else { close };
        let word_end = scan_shell_word_tail(text, after_close);
        if word_end > after_close {
            // If the continuation ends in the same quote (`'a'"'"'b'`), keep
            // the outer quotes; otherwise redact the whole compound word.
            if text.as_bytes().get(word_end - 1) == Some(&q) {
                return (content_start, word_end - 1);
            }
            return (start, word_end);
        }
        return (content_start, close);
    }
    // Unquoted value: scan until unescaped whitespace or delimiter.
    let end = scan_unquoted_assignment_end(text, start);
    (start, end)
}

/// Continue past any immediately adjacent POSIX shell word segments (no
/// intervening whitespace or delimiter), e.g. `'a'\''b'` or `"a"'b'`.
fn scan_shell_word_tail(text: &str, mut pos: usize) -> usize {
    let bytes = text.as_bytes();
    while pos < bytes.len() {
        let b = bytes[pos];
        if b.is_ascii_whitespace()
            || matches!(b, b',' | b';' | b'&' | b')' | b'}' | b']' | b'`' | b'<' | b'>')
        {
            break;
        }
        if b == b'\\' && pos + 1 < bytes.len() {
            if matches!(bytes[pos + 1], b'n' | b'r' | b'\n' | b'\r') {
                break;
            }
            pos = advance_escaped_char(text, pos);
            continue;
        }
        if text[pos..].starts_with("$'") {
            let close = scan_quoted_string_end_multiline(text, pos + 2, b'\'');
            pos = if bytes.get(close) == Some(&b'\'') { close + 1 } else { close };
            continue;
        }
        if b == b'\'' {
            let close = scan_outer_quoted_end_multiline(text, pos + 1, b'\'');
            pos = if bytes.get(close) == Some(&b'\'') { close + 1 } else { close };
            continue;
        }
        if b == b'"' {
            let close = scan_quoted_string_end_multiline(text, pos + 1, b'"');
            pos = if bytes.get(close) == Some(&b'"') { close + 1 } else { close };
            continue;
        }
        let ch = text[pos..].chars().next().unwrap();
        if ch.is_whitespace() {
            break;
        }
        pos += ch.len_utf8();
    }
    pos
}

fn scan_unquoted_assignment_end(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let mut i = start;
    // Keep `${VAR}` / `${VAR:-...}` intact as one token so `$VAR` / `${VAR}`
    // variable references are not split before `}`.
    if text[start..].starts_with("${") {
        let mut j = start + 2;
        while j < bytes.len() {
            let b = bytes[j];
            if b == b'}' {
                return j + 1;
            }
            if b.is_ascii_whitespace()
                || matches!(b, b'\'' | b'"' | b';' | b',' | b'&' | b')' | b']')
            {
                break;
            }
            j += 1;
        }
    }
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            // Stop before JSON-escaped newline/quote (`\n`, `\r`, `\"`).
            if matches!(next, b'n' | b'r' | b'"' | b'\n' | b'\r') {
                break;
            }
            // Otherwise treat as shell escape (e.g. `\ ` or `\'`), advancing
            // across full UTF-8 characters so `\é` stays on a char boundary.
            i = advance_escaped_char(text, i);
            continue;
        }
        let ch = text[i..].chars().next().unwrap();
        if ch.is_whitespace() || matches!(ch, ',' | ';' | '&' | ')' | '}' | ']' | '`' | '<' | '>') {
            break;
        }
        if matches!(ch, '\'' | '"') {
            let after = &text[i + 1..];
            // A quote followed by an alphanumeric char inside an unquoted
            // assignment value (such as `env` printing `NPM_TOKEN=abc'def`) is
            // part of the secret, not a closing quote.
            let closes_outer = after.is_empty()
                || after.starts_with(|c: char| {
                    c.is_whitespace() || matches!(c, ',' | ';' | '&' | ')' | '}' | ']' | '>')
                });
            if closes_outer {
                break;
            }
        }
        i += ch.len_utf8();
    }
    i
}

/// Detector 5: well-known provider token prefixes and JWTs.
fn find_known_tokens(text: &str, out: &mut Vec<Range<usize>>) {
    find_known_tokens_in(text, false, out);
}

/// [`find_known_tokens`]. In the name of something (`is_name`) one can also be joined to
/// the rest by a `_` (`deploy_ptk_…`, `ghp_…_retry`), which in other text makes it a part
/// of an identifier.
fn find_known_tokens_in(text: &str, is_name: bool, out: &mut Vec<Range<usize>>) {
    static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?:",
            r"github_pat_[A-Za-z0-9_]{12,}",
            r"|gh[pousr]_[A-Za-z0-9]{16,}",
            r"|gl(?:pat|ptt|dt|rt|oas)-[A-Za-z0-9_-]{12,}",
            r"|npm_[A-Za-z0-9]{16,}",
            r"|pypi-[A-Za-z0-9_-]{16,}",
            r"|sk-(?:ant|proj|svcacct|admin|live|test)-[A-Za-z0-9_-]{12,}",
            r"|sk-[A-Za-z0-9]{20,}",
            r"|(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{16,}",
            r"|whsec_[A-Za-z0-9]{16,}",
            r"|xox[baprs]-[A-Za-z0-9-]{16,}",
            r"|(?:AKIA|ASIA)[A-Z0-9]{16}",
            r"|AIza[0-9A-Za-z_-]{35}",
            r"|lin_(?:api|oauth)_[A-Za-z0-9]{16,}",
            r"|ptk_[A-Za-z0-9_-]{8,}",
            r"|hf_[A-Za-z0-9]{20,}",
            r"|dckr_pat_[A-Za-z0-9_-]{16,}",
            r"|SG\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}",
            r"|hvs\.[A-Za-z0-9_-]{20,}",
            r"|rubygems_[a-fA-F0-9]{32,}",
            r"|do[po]_v1_[a-f0-9]{64}",
            r"|dapi[a-f0-9]{32}",
            r"|eyJ[A-Za-z0-9_-]{6,}\.(?:eyJ[A-Za-z0-9_-]{2,}|e30)\.[A-Za-z0-9_-]{10,}",
            r")"
        ))
        .unwrap()
    });
    for m in TOKEN.find_iter(text) {
        let tok = m.as_str();
        // Enforce token boundaries so prefixes inside larger words or
        // identifiers (`my_ghp_...`, `npm_foo_bar`, `AKIA...extra`) are ignored.
        // Hyphens are allowed before a token (as in `build-ghp_…` folder or
        // branch names), matching the trailing boundary below.
        if let Some(prev) = m.start().checked_sub(1).map(|i| text.as_bytes()[i])
            && (prev.is_ascii_alphanumeric() || (!is_name && prev == b'_'))
        {
            continue;
        }
        if let Some(&next) = text.as_bytes().get(m.end())
            && (next.is_ascii_alphanumeric() || (!is_name && next == b'_'))
        {
            continue;
        }
        // Require at least one digit only for generic prefixes that could
        // resemble camelCase identifiers (`npm_...`, bare `sk-...`), while
        // redacting letter-only `ptk_` and `hf_` credentials.
        let needs_digit = tok.starts_with("npm_")
            || (tok.starts_with("sk-")
                && !tok.starts_with("sk-ant-")
                && !tok.starts_with("sk-proj-")
                && !tok.starts_with("sk-svcacct-")
                && !tok.starts_with("sk-admin-")
                && !tok.starts_with("sk-live-")
                && !tok.starts_with("sk-test-"));
        if needs_digit && !tok.bytes().any(|b| b.is_ascii_digit()) {
            continue;
        }
        out.push(m.start()..m.end());
    }
}

fn one_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let (raw_len, kept) = one_line_next(rest);
        out.extend(kept);
        let len =
            if raw_len == 0 { rest.chars().next().map_or(1, char::len_utf8) } else { raw_len };
        rest = &rest[len..];
    }
    out.trim().replace(['\n', '\t'], " ")
}

/// Whether `path` uses Windows backslash separators (`C:\…`, `C:/…`, or UNC
/// `\\…`). On Unix hosts, `\` is an ordinary filename character (and can appear
/// inside a password in an address-named folder), so only Windows paths split
/// on it.
fn uses_backslash_separators(path: &str) -> bool {
    let bytes = path.as_bytes();
    let is_windows_drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    is_windows_drive || path.starts_with(r"\\")
}

/// Whether `path` has a Windows/UNC, Cygwin, or Git Bash drive prefix (`//…`,
/// `/\…`, `\/…`, `/<drive>/…`, or `/cygdrive/<drive>/…`) where backslashes act
/// as directory separators alongside `/`, unlike ordinary Unix paths (`/srv/…`)
/// where `\` is a filename character.
fn is_mixed_windows_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    let unc_like =
        bytes.len() >= 2 && matches!(bytes[0], b'/' | b'\\') && matches!(bytes[1], b'/' | b'\\');
    let msys_drive = bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && matches!(bytes[2], b'/' | b'\\');
    let cygdrive = path.strip_prefix("/cygdrive/").is_some_and(|rest| {
        let rb = rest.as_bytes();
        rb.len() >= 2 && rb[0].is_ascii_alphabetic() && matches!(rb[1], b'/' | b'\\')
    });
    unc_like || msys_drive || cygdrive
}

/// Split a host path into `(segment, separator)` pairs on `/`, JSON-escaped
/// `/` (`\/`, `\u002f`), and (when `split_backslash` is true, for Windows paths)
/// literal `\` and `\u005c`, preserving the exact original separators so
/// rejoining without edits is byte-for-byte identical.
fn split_path_segments(path: &str, split_backslash: bool) -> Vec<(&str, &str)> {
    let bytes = path.as_bytes();
    let mut parts = Vec::new();
    let mut seg_start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let sep_len = if bytes[i] == b'/' {
            1
        } else if bytes[i] == b'\\' {
            let mut slashes = i;
            while slashes < bytes.len() && bytes[slashes] == b'\\' {
                slashes += 1;
            }
            if bytes.get(slashes) == Some(&b'/') {
                (slashes + 1) - i
            } else if bytes.get(slashes) == Some(&b'u')
                && let Some(hex) = path.get(slashes + 1..slashes + 5)
                && hex.len() == 4
                && hex.bytes().all(|b| b.is_ascii_hexdigit())
            {
                if hex.eq_ignore_ascii_case("002f")
                    || (split_backslash && hex.eq_ignore_ascii_case("005c"))
                {
                    (slashes + 5) - i
                } else {
                    i = slashes + 5;
                    continue;
                }
            } else if split_backslash {
                slashes - i
            } else {
                i = slashes;
                continue;
            }
        } else {
            let ch = path[i..].chars().next().expect("valid utf-8");
            i += ch.len_utf8();
            continue;
        };
        parts.push((&path[seg_start..i], &path[i..i + sep_len]));
        i += sep_len;
        seg_start = i;
    }
    parts.push((&path[seg_start..], ""));
    parts
}

/// Find the leftmost occurrence of literal `lit` or JSON escape `\\+u<hex>`
/// (case-insensitive) in `text`, returning its `(start, end)` byte range.
fn find_delim(text: &str, lit: char, hex: &str) -> Option<(usize, usize)> {
    let literal = text.find(lit).map(|at| (at, at + lit.len_utf8()));
    let bytes = text.as_bytes();
    let mut escaped: Option<(usize, usize)> = None;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'\\' {
                i += 1;
            }
            if bytes.get(i) == Some(&b'u')
                && let Some(found) = text.get(i + 1..i + 5)
                && found.eq_ignore_ascii_case(hex)
            {
                escaped = Some((start, i + 5));
                break;
            }
        } else {
            i += 1;
        }
    }
    match (literal, escaped) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (a, b) => a.or(b),
    }
}

/// Find the rightmost occurrence of literal `lit` or JSON escape `\\+u<hex>`
/// (case-insensitive) in `text`, returning its `(start, end)` byte range.
fn rfind_delim(text: &str, lit: char, hex: &str) -> Option<(usize, usize)> {
    let literal = text.rfind(lit).map(|at| (at, at + lit.len_utf8()));
    let bytes = text.as_bytes();
    let mut escaped: Option<(usize, usize)> = None;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'\\' {
                i += 1;
            }
            if bytes.get(i) == Some(&b'u')
                && let Some(found) = text.get(i + 1..i + 5)
                && found.eq_ignore_ascii_case(hex)
            {
                escaped = Some((start, i + 5));
                i += 5;
            }
        } else {
            i += 1;
        }
    }
    match (literal, escaped) {
        (Some(a), Some(b)) => Some(if a.0 >= b.0 { a } else { b }),
        (a, b) => a.or(b),
    }
}

/// The path of a clone without the sign-in in the name of a folder that is called as
/// an address is: a worktree's path is shown in more places than its clone's. For
/// new worktrees on machines only. Here, Jujutsu's are found by the name of the
/// folder they are in, so that one has to stay the same.
pub(crate) fn without_sign_in_parts(repo_path: &str) -> String {
    let mut before = "";
    let mut out = String::with_capacity(repo_path.len());
    let mut pending_sep = "";
    let split_backslash = uses_backslash_separators(repo_path);
    for (whole, sep) in split_path_segments(repo_path, split_backslash) {
        // What is asked for first: it can have an `@` in it.
        let part = &whole[..whole.len() - query_of_part(whole).map_or(0, str::len)];
        let sign_in = sign_in_of_part(before, part);
        before = if part.is_empty() { before } else { part };
        if whole.is_empty() || !part.is_empty() {
            out.push_str(pending_sep);
            out.push_str(&part[sign_in.map_or(0, str::len)..]);
            pending_sep = sep;
        }
    }
    out
}

/// Whether a folder is called as an address starts, unlike the drive in `C:/app@2`.
fn is_scheme(part: &str) -> bool {
    let scheme = part.strip_suffix(':').or_else(|| {
        rfind_delim(part, ':', "003a")
            .filter(|&(_, end)| end == part.len())
            .map(|(s, _)| &part[..s])
    });
    scheme.is_some_and(is_single_slash_scheme)
}

/// What an address asks for (`?access_token=…`), at the end of a folder's name.
fn query_of_part(part: &str) -> Option<&str> {
    let (at, _) = find_delim(part, '?', "003f")?;
    find_delim(&part[at..], '=', "003d")?;
    Some(&part[at..])
}

/// The sign-in at the start of a folder's name, with its `@`, where `before` is the
/// name of the folder it is in. Right after an address's `https:`, or with a
/// password, it is one whatever follows. Otherwise not the user everyone has
/// (`git@`), nor a name with a version (`app@2.0`).
fn sign_in_of_part<'a>(before: &str, part: &'a str) -> Option<&'a str> {
    let (at_start, at_end) = rfind_delim(part, '@', "0040")?;
    let (user, host) = (&part[..at_start], &part[at_end..]);
    // What is left has to be a name of a folder.
    if user.is_empty() || host.chars().all(|c| c == '.') {
        return None;
    }
    let is_after_scheme = is_scheme(before);
    let numbers = host.strip_prefix('v').unwrap_or(host);
    let is_version = numbers.starts_with(|c: char| c.is_ascii_digit())
        && numbers.chars().all(|c| c.is_ascii_digit() || c == '.')
        && numbers.split('.').count() != 4;
    let has_colon = find_delim(user, ':', "003a").is_some();
    let is_one = is_after_scheme || has_colon || !(user == "git" || is_version);
    is_one.then(|| &part[..at_end])
}

/// What was said of a clone on a machine, without the sign-ins in its path, and
/// without what else that path tells to be a secret. Git can give that path with links
/// resolved, so each is looked for alone.
pub fn without_sign_ins_of_path(repo_path: &str, said: &str) -> String {
    let mut before = "";
    let mut sign_ins: Vec<&str> = Vec::new();
    for part in repo_path.split('/').filter(|part| !part.is_empty()) {
        let query = query_of_part(part);
        sign_ins.extend(query);
        let part = &part[..part.len() - query.map_or(0, str::len)];
        sign_ins.extend(sign_in_of_part(before, part));
        before = part;
    }
    // One can be the end of a longer one.
    sign_ins.sort_by_key(|sign_in| std::cmp::Reverse(sign_in.len()));
    let said = sign_ins.iter().fold(said.to_owned(), |said, sign_in| said.replace(sign_in, ""));
    match extract_path_secrets(repo_path).known_values {
        known if known.is_empty() => said,
        known => without_secrets_in_plain_output_with_known(&said, &known),
    }
}

/// Decode JSON path and URL delimiter escapes (`\/` and `\uXXXX` for `/`, `\`,
/// `:`, `@`, `?`, `#`, `=`) for secret extraction from a host path.
fn unescape_path_delimiters(text: &str) -> String {
    if !text.contains('\\') {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'\\' {
                i += 1;
            }
            if bytes.get(i) == Some(&b'/') {
                out.push('/');
                i += 1;
                continue;
            }
            if bytes.get(i) == Some(&b'u')
                && let Some(hex) = text.get(i + 1..i + 5)
                && hex.len() == 4
                && hex.bytes().all(|b| b.is_ascii_hexdigit())
                && let Ok(code) = u16::from_str_radix(hex, 16)
                && let Some(ch) = match code {
                    0x0023 => Some('#'),
                    0x002f => Some('/'),
                    0x003a => Some(':'),
                    0x003d => Some('='),
                    0x003f => Some('?'),
                    0x0040 => Some('@'),
                    0x005c => Some('\\'),
                    _ => None,
                }
            {
                out.push(ch);
                i += 5;
                continue;
            }
            out.push_str(&text[start..i]);
        } else {
            let ch = text[i..].chars().next().expect("valid utf-8");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// A delimiter-bounded secret span extracted from a host path (`sign_in@`,
/// `?query`, `#fragment`), matched escape-aware while keeping the boundary
/// delimiter intact so unrelated URLs and assignments never lose delimiters.
#[derive(PartialEq, Eq)]
enum DelimSpan {
    /// Sign-in ending in `@` (`user:pass@`); hides the prefix before `@`.
    SignIn(String),
    /// Query or fragment starting with `?` or `#`; hides the suffix after it.
    QueryOrFragment(String),
}

impl DelimSpan {
    fn as_str(&self) -> &str {
        match self {
            Self::SignIn(s) | Self::QueryOrFragment(s) => s,
        }
    }

    fn replacement(&self) -> &'static str {
        match self {
            Self::SignIn(_) => "…@",
            Self::QueryOrFragment(s) if s.starts_with('?') => "?…",
            Self::QueryOrFragment(_) => "#…",
        }
    }
}

/// Secrets carried inside a host path that may be echoed back by Git or the
/// host runner (verbatim, with links resolved, JSON-escaped, or repeated bare).
struct PathSecrets {
    /// Non-address secrets and sign-in/token values to pass into the single
    /// `without_secrets_in_plain_output_with_known_and_ranges` pass.
    known_values: Vec<String>,
    /// Delimiter-bounded `(sign-in, query, fragment)` spans matched in parallel
    /// with output redaction and re-applied after control-character stripping.
    delim_spans: Vec<DelimSpan>,
    /// Per-segment non-address redactions (such as `PASSWORD=pw` under a long
    /// parent directory) applied after output redaction.
    seg_spans: Vec<(String, String)>,
}

fn extract_path_secrets(path: &str) -> PathSecrets {
    let mut variants: Vec<String> = Vec::new();
    let mut push_variant = |v: String| {
        if !v.is_empty() && !variants.iter().any(|existing| existing == &v) {
            variants.push(v);
        }
    };
    push_variant(path.to_owned());
    push_variant(unescape_path_delimiters(path));
    let one = one_line(path);
    push_variant(one.clone());
    push_variant(unescape_path_delimiters(&one));

    let mut known_values: Vec<String> = Vec::new();
    let mut delim_spans: Vec<DelimSpan> = Vec::new();
    let mut seg_spans: Vec<(String, String)> = Vec::new();
    let mut bare_values: Vec<String> = Vec::new();
    let mut push_known = |vals: CollectedSecrets| {
        for val in vals.as_extra_list() {
            if !val.is_empty() && !known_values.iter().any(|existing| existing == &val) {
                known_values.push(val);
            }
        }
    };
    let mut push_delim = |span: DelimSpan| {
        if !span.as_str().is_empty() && !delim_spans.iter().any(|existing| existing == &span) {
            delim_spans.push(span);
        }
    };
    let mut push_seg = |span: String, repl: String| {
        if !span.is_empty() && !seg_spans.iter().any(|(existing, _)| existing == &span) {
            seg_spans.push((span, repl));
        }
    };
    let mut push_bare = |val: String| {
        if !val.is_empty() && !bare_values.iter().any(|existing| existing == &val) {
            bare_values.push(val);
        }
    };

    for variant in &variants {
        push_known(without_secrets_in_output_collecting(variant).1);
        let mut before = "";
        let split_backslash = uses_backslash_separators(variant);
        let mixed_windows = !split_backslash && is_mixed_windows_path(variant);
        for (whole, _) in split_path_segments(variant, split_backslash) {
            let query = query_of_part(whole);
            if let Some(q) = query {
                push_delim(DelimSpan::QueryOrFragment(q.to_owned()));
            }
            let part = &whole[..whole.len() - query.map_or(0, str::len)];
            if !whole.is_empty() {
                push_known(without_secrets_in_output_collecting(whole).1);
                let redacted_seg = without_secrets_in_plain_path(whole);
                if redacted_seg != whole {
                    push_seg(whole.to_owned(), redacted_seg);
                }
                if !split_backslash && whole.contains('\\') {
                    for tail in tails_after_backslashes(whole) {
                        push_known(without_secrets_in_output_collecting(tail).1);
                        let redacted_tail = without_secrets_in_plain_path(tail);
                        if redacted_tail != tail {
                            push_seg(tail.to_owned(), redacted_tail);
                        }
                    }
                    // For mixed-separator Windows/UNC, Cygwin, or Git Bash paths,
                    // also collect bare values from individual backslash-separated
                    // pieces without splitting ordinary Unix filenames whose `\`
                    // is inside a password.
                    if mixed_windows {
                        for (bs_part, _) in split_path_segments(whole, true) {
                            if !bs_part.is_empty() {
                                for val in
                                    without_secrets_in_output_collecting(bs_part).1.as_extra_list()
                                {
                                    push_bare(val);
                                }
                            }
                        }
                    }
                }
            }
            if let Some(sign_in) = sign_in_of_part(before, part) {
                push_delim(DelimSpan::SignIn(sign_in.to_owned()));
                if let Some((at_start, _)) = rfind_delim(sign_in, '@', "0040") {
                    let userinfo = &sign_in[..at_start];
                    if let Some((_, colon_end)) = find_delim(userinfo, ':', "003a") {
                        let pass = &userinfo[colon_end..];
                        if !pass.is_empty() {
                            push_bare(pass.to_owned());
                        }
                    }
                }
            }
            before = if part.is_empty() { before } else { part };
        }

        // For any non-path-only URL inside `variant` (such as `https://` or
        // single-slash `https:/`), extract its query/fragment tail even when
        // it has no `=` or follows a folder name containing spaces, plus any
        // token-like path segments.
        let is_in_scheme = |c: char| c.is_ascii_alphanumeric() || "+.-".contains(c);
        for (colon, _) in variant.match_indices(':') {
            let scheme = variant[..colon].rsplit(|c| !is_in_scheme(c)).next().unwrap_or_default();
            if scheme.is_empty() || has_only_a_path(scheme) {
                continue;
            }
            let rest_after_colon = &variant[colon + 1..];
            let after = if rest_after_colon.starts_with("//") {
                colon + 3
            } else if rest_after_colon.starts_with('/') && is_single_slash_scheme(scheme) {
                colon + 2
            } else {
                continue;
            };
            let rest = &variant[after..];
            let first_slash = rest.find('/');
            let auth_end = first_slash.unwrap_or(rest.len());
            let after_auth = match first_slash {
                Some(slash) => slash,
                None => rest[..auth_end].rfind('@').map_or(0, |at| at + 1),
            };
            let tail = &rest[after_auth..];
            if let Some(q_at) = tail.find(['?', '#']) {
                let q = &tail[q_at..];
                if q.len() > 1 {
                    push_delim(DelimSpan::QueryOrFragment(q.to_owned()));
                }
            }
            let path_part = &tail[..tail.find(['?', '#']).unwrap_or(tail.len())];
            let skip = usize::from(after_auth == 0);
            for seg in path_part.split('/').skip(skip) {
                if looks_like_token(seg) {
                    push_bare(seg.to_owned());
                }
            }
        }
    }

    delim_spans.sort_by_key(|span| std::cmp::Reverse(span.as_str().len()));
    seg_spans.sort_by_key(|(span, _)| std::cmp::Reverse(span.len()));
    for val in bare_values {
        if !known_values.iter().any(|existing| existing == &val) {
            known_values.push(val);
        }
    }
    PathSecrets { known_values, delim_spans, seg_spans }
}

fn char_escape_pattern(c: char) -> String {
    let plain = c.to_string();
    let pct: String = plain.bytes().map(|b| format!("%{b:02x}")).collect();
    let mut utf16 = [0u16; 2];
    let unicode: String =
        c.encode_utf16(&mut utf16).iter().map(|u| format!(r"\\+u(?i:{u:04x})")).collect();
    let mut forms = vec![regex::escape(&plain), format!("(?i:{pct})"), unicode];
    match c {
        '/' => forms.push(r"\\+/".to_owned()),
        '"' => forms.push(r#"\\+""#.to_owned()),
        '\\' => forms.push(r"\\+".to_owned()),
        '\'' => forms.push(r"\\+'".to_owned()),
        _ => {}
    }
    format!("(?:{})", forms.join("|"))
}

fn escape_aware_seq(needle: &str, has_noise: bool) -> String {
    let noise = r"(?:\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\r)*";
    let mut pattern = String::with_capacity(needle.len() * 16);
    for (idx, c) in needle.chars().enumerate() {
        if has_noise && idx > 0 {
            pattern.push_str(noise);
        }
        pattern.push_str(&char_escape_pattern(c));
    }
    pattern
}

/// Find the byte ranges in `text` corresponding to the secret portion of `span`
/// (before the trailing `@` for sign-ins, or after the leading `?`/`#` for
/// queries/fragments), matched escape-aware across percent, JSON, and CSI/OSC/`\r`
/// encodings without modifying `text`. Also records any matched percent-encoded
/// boundary delimiter (`%40` -> `@`, `%3f` -> `?`, `%23` -> `#`) by exact byte
/// range in `delim_rewrites` so only that matched delimiter is normalized.
fn find_delim_secret_ranges(
    text: &str,
    span: &DelimSpan,
    out: &mut Vec<Range<usize>>,
    delim_rewrites: &mut Vec<(Range<usize>, char)>,
) {
    let raw = span.as_str();
    if raw.is_empty() || text.is_empty() {
        return;
    }
    let has_noise = text.contains('\x1b') || text.contains('\r');
    let noise = if has_noise {
        r"(?:\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\r)*"
    } else {
        ""
    };
    let (pattern, delim_char) = match span {
        DelimSpan::SignIn(s) => {
            let Some((at_start, _)) = rfind_delim(s, '@', "0040") else { return };
            let secret = &s[..at_start];
            if secret.is_empty() {
                return;
            }
            (
                format!(
                    "({}){}({})",
                    escape_aware_seq(secret, has_noise),
                    noise,
                    char_escape_pattern('@')
                ),
                '@',
            )
        }
        DelimSpan::QueryOrFragment(s) => {
            let (delim, rest) = if let Some(rest) = s.strip_prefix('?') {
                ('?', rest)
            } else if let Some(rest) = s.strip_prefix('#') {
                ('#', rest)
            } else if let Some((_, end)) = find_delim(s, '?', "003f").filter(|&(st, _)| st == 0) {
                ('?', &s[end..])
            } else if let Some((_, end)) = find_delim(s, '#', "0023").filter(|&(st, _)| st == 0) {
                ('#', &s[end..])
            } else {
                return;
            };
            if rest.is_empty() {
                return;
            }
            (
                format!(
                    "({}){}({})",
                    char_escape_pattern(delim),
                    noise,
                    escape_aware_seq(rest, has_noise)
                ),
                delim,
            )
        }
    };
    let (secret_group, delim_group) = match span {
        DelimSpan::SignIn(_) => (1, 2),
        DelimSpan::QueryOrFragment(_) => (2, 1),
    };
    if let Ok(re) = Regex::new(&pattern) {
        for cap in re.captures_iter(text) {
            if let Some(m) = cap.get(secret_group) {
                out.push(m.start()..m.end());
            }
            if let Some(d) = cap.get(delim_group)
                && d.as_str().starts_with('%')
            {
                delim_rewrites.push((d.start()..d.end(), delim_char));
            }
        }
    }
}

/// Replace `needle` in `text` whether its characters appear verbatim,
/// percent-encoded (`%XX`), JSON-escaped (`\/`, `\"`, `\\`, `\'`, `\uXXXX`),
/// or split by ANSI CSI/OSC escape sequences or carriage returns.
fn replace_escape_aware(text: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() || text.is_empty() {
        return text.to_owned();
    }
    let has_noise = text.contains('\x1b') || text.contains('\r');
    let pattern = escape_aware_seq(needle, has_noise);
    match Regex::new(&pattern) {
        Ok(re) => re.replace_all(text, regex::NoExpand(replacement)).into_owned(),
        Err(_) => text.replace(needle, replacement),
    }
}

/// Yield the remainder of `seg` after each literal backslash (or `\u005c`),
/// skipping JSON escapes (`\/` and other `\uXXXX`).
fn tails_after_backslashes(seg: &str) -> Vec<&str> {
    let mut tails = Vec::new();
    let mut scan = 0;
    while let Some(rel) = seg[scan..].find('\\') {
        let bs = scan + rel;
        let mut after_bs = bs;
        while after_bs < seg.len() && seg.as_bytes()[after_bs] == b'\\' {
            after_bs += 1;
        }
        if seg.as_bytes().get(after_bs) == Some(&b'/') {
            scan = after_bs + 1;
            continue;
        }
        if seg.as_bytes().get(after_bs) == Some(&b'u')
            && let Some(hex) = seg.get(after_bs + 1..after_bs + 5)
            && hex.len() == 4
            && hex.bytes().all(|b| b.is_ascii_hexdigit())
        {
            if hex.eq_ignore_ascii_case("005c") {
                after_bs += 5;
            } else {
                scan = after_bs + 5;
                continue;
            }
        }
        if after_bs < seg.len() {
            tails.push(&seg[after_bs..]);
        }
        scan = after_bs;
    }
    tails
}

/// Redact secret assignments that follow a literal `\` inside a `/`-segment
/// (such as `/srv/archive\PASSWORD=orchid-7429/app`), keeping the full tail
/// after `\` together so a later `\` inside a Unix password stays redacted too.
fn redact_after_backslashes_in_segment(seg: &str) -> String {
    if !seg.contains('\\') {
        return seg.to_owned();
    }
    let mut cur = seg.to_owned();
    let mut scan = 0;
    while let Some(rel) = cur[scan..].find('\\') {
        let bs = scan + rel;
        let mut after_bs = bs;
        while after_bs < cur.len() && cur.as_bytes()[after_bs] == b'\\' {
            after_bs += 1;
        }
        if cur.as_bytes().get(after_bs) == Some(&b'/') {
            scan = after_bs + 1;
            continue;
        }
        if cur.as_bytes().get(after_bs) == Some(&b'u')
            && let Some(hex) = cur.get(after_bs + 1..after_bs + 5)
            && hex.len() == 4
            && hex.bytes().all(|b| b.is_ascii_hexdigit())
        {
            if hex.eq_ignore_ascii_case("005c") {
                after_bs += 5;
            } else {
                scan = after_bs + 5;
                continue;
            }
        }
        let tail = &cur[after_bs..];
        let redacted_tail = without_secrets_in_plain_path(tail);
        if redacted_tail != tail {
            cur.replace_range(after_bs.., &redacted_tail);
        }
        scan = after_bs;
    }
    cur
}

/// Redact each segment of `path` for both non-address secrets and sign-ins /
/// queries without letting one pass strip the delimiter needed by the other:
/// if both a sign-in and a non-address secret match the same segment body
/// (e.g. `PASSWORD=orchid@private-west` or `alice:orchid-password=west@forge`),
/// replace the whole segment body with `…`.
fn redact_host_path_segments(path: &str, keep_redacted_scheme_signin: bool) -> String {
    let mut before = "";
    let mut out = String::with_capacity(path.len());
    let mut pending_sep = "";
    let split_backslash = uses_backslash_separators(path);
    for (whole, sep) in split_path_segments(path, split_backslash) {
        let query = query_of_part(whole);
        let part = &whole[..whole.len() - query.map_or(0, str::len)];
        let prev_before = before;
        let sign_in = sign_in_of_part(prev_before, part);
        before = if part.is_empty() { before } else { part };
        if whole.is_empty() || !part.is_empty() {
            out.push_str(pending_sep);
            if !part.is_empty() {
                let redacted_part = without_secrets_in_plain_path(part);
                let has_non_addr = redacted_part != part;
                let cleaned = match (sign_in, has_non_addr) {
                    (Some(_), true) => "…".to_owned(),
                    (Some("…@"), false)
                        if keep_redacted_scheme_signin && is_scheme(prev_before) =>
                    {
                        part.to_owned()
                    }
                    (Some(si), false) => part[si.len()..].to_owned(),
                    (None, true) => redacted_part,
                    (None, false) => part.to_owned(),
                };
                if !split_backslash && cleaned.contains('\\') {
                    out.push_str(&redact_after_backslashes_in_segment(&cleaned));
                } else {
                    out.push_str(&cleaned);
                }
            }
            pending_sep = sep;
        }
    }
    out
}

/// `path` up to its first folder whose name is a sign-in with a non-address
/// secret in it (`alice:orchid-password=west@forge`), and `…@…` from there on.
/// Hiding that secret takes the `@` with it, and then nothing tells that the
/// `alice:orchid-` before it is part of a sign-in, so this is looked for in the
/// path as it was given. What follows is left out because the secret can go on in
/// it. The `@` is kept for an address the folder is in the middle of
/// (`https://user:pa/b:c-password=w@host`). A folder right after an address's
/// `https:` is that address's sign-in, which is hidden as a whole already.
fn cut_at_sign_in_with_secret(path: &str) -> Cow<'_, str> {
    let mut before = "";
    let mut at = 0;
    for (whole, sep) in split_path_segments(path, uses_backslash_separators(path)) {
        let part = &whole[..whole.len() - query_of_part(whole).map_or(0, str::len)];
        if !is_scheme(before)
            && sign_in_of_part(before, part).is_some()
            && without_secrets_in_plain_path(part) != part
        {
            // The same secret can be in a folder before this one.
            let secrets = without_secrets_in_output_collecting(part).1;
            let cut = format!("{}…@…", &path[..at]);
            return Cow::Owned(without_secrets_in_output_with_extra(&cut, &secrets));
        }
        before = if part.is_empty() { before } else { part };
        at += whole.len() + sep.len();
    }
    Cow::Borrowed(path)
}

/// Redact secrets in a path (URLs, standalone credentials, and scheme-less
/// sign-in or query path components) while preserving line breaks and already-
/// redacted URL `…@` markers so callers that quote/escape multiline paths can
/// still detect them.
pub(crate) fn redact_path_preserving_breaks(path: &str) -> String {
    let text = cut_at_sign_in_with_secret(path);
    redact_host_path_segments(&without_secrets_in_plain_path(&text), true)
}

/// A folder path, to be shown in a notice or timeout error: on one line,
/// without secrets in any address (including single-slash or escaped forms, and
/// across escape sequences), without non-address secrets (even under long
/// parent directories or after backslashes), and without scheme-less sign-in or
/// query path parts.
pub fn shown_host_path(path: &str) -> String {
    let hide = |text: &str| {
        let text = cut_at_sign_in_with_secret(text);
        redact_host_path_segments(&without_secrets_in_plain_path(&text), false)
    };
    let shown = hide(&one_line(&hide(path)));
    let starts_sequence = |c: char| c == '\x1b' || ('\u{80}'..='\u{9f}').contains(&c);
    match first_address_prefix_end(&shown) {
        Some(end) if path.contains(starts_sequence) => format!("{}…", &shown[..end]),
        _ => shown,
    }
}

/// Redact secrets from an error returned while inspecting `path`,
/// including JSON-escaped or escape-split addresses and any secret carried
/// inside `path` itself (whether echoed verbatim, with links resolved,
/// JSON-escaped, repeated bare, or after control-character stripping).
pub(crate) fn redact_host_path_error(path: &str, error: &str) -> String {
    redact_host_paths_error(&[path], error)
}

/// Like [`redact_host_path_error`], merging secrets from every path in `paths`
/// before running output redaction so neither path's pass can erase a delimiter
/// needed to redact the other.
pub(crate) fn redact_host_paths_error(paths: &[&str], error: &str) -> String {
    let mut all_known: Vec<String> = Vec::new();
    let mut delim_spans: Vec<DelimSpan> = Vec::new();
    let mut seg_spans: Vec<(String, String)> = Vec::new();
    for &path in paths {
        let secrets = extract_path_secrets(path);
        for val in secrets.known_values {
            if !all_known.iter().any(|existing| existing == &val) {
                all_known.push(val);
            }
        }
        for span in secrets.delim_spans {
            if !delim_spans.iter().any(|existing| existing == &span) {
                delim_spans.push(span);
            }
        }
        for (span, repl) in secrets.seg_spans {
            if !seg_spans.iter().any(|(existing, _)| existing == &span) {
                seg_spans.push((span, repl));
            }
        }
    }
    delim_spans.sort_by_key(|span| std::cmp::Reverse(span.as_str().len()));
    seg_spans.sort_by_key(|(span, _)| std::cmp::Reverse(span.len()));
    for val in without_secrets_in_output_collecting(error).1.as_extra_list() {
        if !all_known.iter().any(|existing| existing == &val) {
            all_known.push(val);
        }
    }
    let mut ordered_paths: Vec<&str> = paths.to_vec();
    ordered_paths.sort_by_key(|path| std::cmp::Reverse(path.len()));
    let path_rewrites: Vec<(&str, String, String)> = ordered_paths
        .into_iter()
        .map(|path| (path, shown_host_path(path), one_line(path)))
        .collect();
    let hide_paths = |text: &str| {
        let mut out = text.to_owned();
        for (path, shown, one) in &path_rewrites {
            if !path.trim().is_empty() && shown != path {
                out = out.replace(path, shown);
            }
            if !one.is_empty() && one != path && one != shown {
                out = out.replace(one, shown);
            }
        }
        out
    };
    // 1. Find the secret byte ranges of every path sign-in / query / fragment
    //    on the unmodified `error`, then merge them in parallel with plain
    //    output redaction (with all path- and error-derived known values) so
    //    neither pass can erase a label, CLI flag, or URL delimiter needed by
    //    the other, overlapping values merge in one pass, and `\r`-split bare
    //    passwords are caught before `\r` becomes `\n`.
    let mut extra_hidden = Vec::new();
    let mut delim_rewrites = Vec::new();
    for span in &delim_spans {
        find_delim_secret_ranges(error, span, &mut extra_hidden, &mut delim_rewrites);
    }
    let mut clean = without_secrets_in_plain_output_with_known_and_ranges(
        error,
        &all_known,
        &extra_hidden,
        &delim_rewrites,
    );
    // 2. Re-apply path, delimiter, and per-segment redactions after all control
    //    and escape sequences have been stripped.
    clean = hide_paths(&clean);
    for span in &delim_spans {
        clean = replace_escape_aware(&clean, span.as_str(), span.replacement());
    }
    for (span, replacement) in &seg_spans {
        clean = replace_escape_aware(&clean, span, replacement);
    }
    clean
}

/// Collect all secret values identifiable from `said` (both as written and
/// after stripping terminal escape sequences and bare `\r` characters) so
/// bare copies echoed on another stream (such as `stderr` after `stdout`)
/// can also be redacted.
pub(crate) fn collect_secrets_in_plain_output(said: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |vals: CollectedSecrets| {
        for val in vals.as_extra_list() {
            if !val.is_empty() && !out.iter().any(|existing| existing == &val) {
                out.push(val);
            }
        }
    };
    push(without_secrets_in_output_collecting(said).1);
    if has_escapes_or_controls(said) {
        let stripped = strip_terminal_escapes(said);
        push(without_secrets_in_output_collecting(&stripped).1);
        if stripped.contains('\r') {
            let no_cr = stripped.replace('\r', "");
            push(without_secrets_in_output_collecting(&no_cr).1);
        }
    }
    out
}

/// Collect all secret values (including sign-in passwords and non-address
/// secrets) identifiable from `paths`, so bare copies echoed in sibling
/// fields (such as a branch name) can also be redacted.
pub(crate) fn path_known_secrets(paths: &[&str]) -> Vec<String> {
    let mut known = Vec::new();
    for &path in paths {
        for val in extract_path_secrets(path).known_values {
            if !known.iter().any(|existing| existing == &val) {
                known.push(val);
            }
        }
    }
    known
}

/// Like [`names_without_secrets`], also stripping scheme-less sign-in and query
/// path components (and bare passwords extracted from them) across all `paths`,
/// without ever substituting a parent directory's name when a child's own final
/// segment was completely stripped (e.g. `/srv/parent/?view=compact`).
pub(crate) fn host_names_without_secrets(paths: &[&str]) -> String {
    let mut shared: Vec<String> = Vec::new();
    for path in paths {
        for val in extract_path_secrets(path).known_values {
            if !shared.iter().any(|existing| existing == &val) {
                shared.push(val);
            }
        }
    }
    let shown = paths.iter().map(|path| {
        let split_backslash = uses_backslash_separators(path);
        let trimmed = if split_backslash {
            path.trim_end_matches(['/', '\\'])
        } else {
            path.trim_end_matches('/')
        };
        let parent = if split_backslash {
            trimmed.rfind(['/', '\\']).map(|idx| &trimmed[..idx])
        } else {
            trimmed.rfind('/').map(|idx| &trimmed[..idx])
        };
        let shown_path = shown_host_path(trimmed);
        let name = match parent.filter(|p| !p.is_empty()) {
            Some(parent) => {
                let shown_parent = shown_host_path(parent);
                let rest = shown_path
                    .strip_prefix(&shown_parent)
                    .map(|s| {
                        if split_backslash {
                            s.trim_start_matches(['/', '\\'])
                        } else {
                            s.trim_start_matches('/')
                        }
                    })
                    .filter(|s| !s.is_empty());
                match rest {
                    Some(rest) => {
                        if split_backslash {
                            rest.rsplit(['/', '\\']).next().unwrap_or("…")
                        } else {
                            rest.rsplit('/').next().unwrap_or("…")
                        }
                    }
                    None => "…",
                }
            }
            None => {
                if split_backslash {
                    shown_path.rsplit(['/', '\\']).next().unwrap_or("…")
                } else {
                    shown_path.rsplit('/').next().unwrap_or("…")
                }
            }
        };
        without_secrets_in_plain_output_with_known(name, &shared)
    });
    shown.collect::<Vec<_>>().join(", ")
}

/// Taking known secrets (and `Bearer` tokens) out of text that is shown to
/// people, logged or given to an agent, even when broken up by escape
/// sequences, split over lines, or written as JSON / form-encoded.
mod known {
    use std::ops::Range;

    use super::{json_escape, one_line_next, sanitize_next, strip_next};

    pub const REDACTED: &str = "[REDACTED]";

    /// From how many characters on a secret is also found over two lines, or
    /// with a piece of it taken for part of an escape sequence. A shorter one
    /// could be found in text that has nothing to do with it.
    const LONG: usize = 8;

    /// How many times over a secret can be encoded and still be found: JSON can
    /// be quoted in JSON.
    const LEVELS: usize = 3;

    /// How white space or Markdown quoting between pieces of a long secret is
    /// bridged.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Fold {
        /// Only line breaks (raw text from a tracker or agent).
        None,
        /// Plain spaces too (text already folded with `one_line`).
        Spaces,
        /// Spaces and Markdown blockquote markers (`> `) after line breaks
        /// (saved agent prompts formatted by `issue_agent_prompt` /
        /// `quote_lines`).
        Prompt,
    }

    /// `text` without `secrets`, whole, broken up or written as JSON (or Rust
    /// debug escapes such as `\u{1b}`).
    pub fn redact<'a>(text: &str, secrets: impl IntoIterator<Item = &'a str>) -> String {
        without(text, find_all(&views(text, &[json_or_rust_escape]), secrets, Fold::None))
    }

    /// As [`redact`], for text that was already folded to one line (`one_line`
    /// turns line breaks into spaces, so a long secret split over two lines now
    /// has spaces in the middle).
    pub fn redact_folded<'a>(text: &str, secrets: impl IntoIterator<Item = &'a str>) -> String {
        without(text, find_all(&views(text, &[json_or_rust_escape]), secrets, Fold::Spaces))
    }

    /// As [`redact_folded`], also bridging `>` blockquote markers after line
    /// breaks in saved agent prompts.
    pub fn redact_prompt<'a>(text: &str, secrets: impl IntoIterator<Item = &'a str>) -> String {
        without(text, find_all(&views(text, &[json_or_rust_escape]), secrets, Fold::Prompt))
    }

    /// As [`redact`], for `secrets` that were sent in a form: also as they are
    /// encoded there.
    pub fn redact_sent_in_form(text: &str, secrets: &[&str]) -> String {
        let views = views(text, &[json_or_rust_escape, percent_escape]);
        let mut found = find_all(&views, secrets.iter().copied(), Fold::None);
        // A form has `+` for a space. A `+` of the secret's own can be left as
        // it is by others, so the views do not take it for a space.
        for secret in secrets.iter().filter(|secret| secret.contains(' ')) {
            found.extend(find_all(&views, [secret.replace(' ', "+").as_str()], Fold::None));
        }
        without(text, found)
    }

    /// As [`redact`], and without the tokens of `Bearer` headers, which need
    /// not be secrets Tempest knows of.
    pub fn redact_with_bearer_tokens<'a>(
        text: &str,
        secrets: impl IntoIterator<Item = &'a str>,
    ) -> String {
        let views = views(text, &[json_or_rust_escape]);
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
                found.extend(
                    find(&view.text, secret, fold).into_iter().map(|range| view.origin(range)),
                );
            }
        }
        found
    }

    /// A text as it reads once decoded.
    struct View {
        text: String,
        /// Where each byte of it is from, and at the end the length of the
        /// original. For all bytes of a character that is where the character,
        /// or what stood for it, starts.
        origins: Vec<usize>,
    }

    /// The character an escape at the start of a text stands for, and the
    /// length of the escape. `None` if there is none.
    type Decode = fn(&str) -> Option<(char, usize)>;

    impl View {
        fn origin(&self, range: Range<usize>) -> Range<usize> {
            self.origins[range.start]..self.origins[range.end]
        }

        /// Where what is at `at` ends, if it is in one of `known`: ranges of
        /// the original, in order.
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

    /// `text` as it is, and as it reads decoded: up to [`LEVELS`] times with
    /// each of `decoders`, one kind after the other.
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

    /// JSON escapes (`\n`, `\"`, `\u001b`, ...) plus Rust `Debug` unicode
    /// escapes (`\u{1b}`, as `serde` writes ESC in schema type-mismatch errors).
    fn json_or_rust_escape(text: &str) -> Option<(char, usize)> {
        if let Some(decoded) = json_escape(text) {
            return Some(decoded);
        }
        let rest = text.strip_prefix("\\u{")?;
        let close = rest.find('}')?;
        if close == 0 || close > 6 {
            return None;
        }
        let hex = &rest[..close];
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let code = u32::from_str_radix(hex, 16).ok()?;
        let c = char::from_u32(code)?;
        Some((c, 3 + close + 1))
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
        /// Where the text can be after `c`, with `rest` to follow. Where
        /// sequences are read in more than one way, that is all of them. Empty
        /// if `c` is no part of one.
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
        // White space is a single space here, which any white space matches:
        // line endings change on the way.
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

    /// Where `wanted` is in `text`, going by `same` for what is the same
    /// character. See [`LONG`] for `long`. `fold` controls whether spaces
    /// (`one_line`) and Markdown blockquote markers (`> `) after line breaks
    /// bridge pieces of a `long` secret.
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
                let breaks =
                    is_line_break(c) || next_line || (fold != Fold::None && c.is_whitespace());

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
                    // Only the start of a sequence, with a piece of the secret
                    // next.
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

    /// How the start of a text is read: how long the character or escape
    /// sequence there is, and the character that is left of it.
    type Read = fn(&str) -> (usize, Option<char>);

    /// The text as it is, and as it is for the command line, in a prompt and in
    /// a line of the app. These read escape sequences each in their own way,
    /// and what is a token can depend on it, so tokens are looked for in each
    /// of them.
    const READERS: [Read; 4] = [read_next, strip_next, sanitize_next, one_line_next];

    /// Where the tokens of `Bearer` headers are in `view`, going by `read`. A
    /// secret in `known` (see [`View::end_of_known`]) does not end a token,
    /// whatever is in it.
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
    /// as in `"`, `\'` or `("`, with any escape sequences. 0 if there is no
    /// quote: an escape sequence right before the token can have a piece of it.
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

    /// What is before a token, up to the last white space. An escape sequence
    /// right before the token is not in it: it can have a piece of the token.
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

    /// Reads what is stripped as something that was meant to be: a code only up
    /// to what does not belong in one, and what does not end only as its start.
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
            return text.len()
                - end.strip_prefix(|c| ('@'..='~').contains(&c)).unwrap_or(end).len();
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
            return text.len()
                - end.strip_prefix(|c: char| c.is_ascii_graphic()).unwrap_or(end).len();
        }
        text.chars()
            .next()
            .filter(|c| c.is_control() && !c.is_whitespace())
            .map_or(0, char::len_utf8)
    }

    #[cfg(test)]
    mod tests {
        use super::super::strip_terminal_escapes;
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

        /// As `issue::one_line`, using the local `one_line_next` reader.
        fn one_line(text: &str) -> String {
            let mut at = 0;
            let lines: String = std::iter::from_fn(|| {
                let (len, kept) = one_line_next(text.get(at..).filter(|rest| !rest.is_empty())?);
                at += len;
                Some(kept)
            })
            .flatten()
            .collect();
            lines.trim().replace(['\n', '\t'], " ")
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
            for text in [
                "ptk_\x1b[demo1234",
                "ptk_\x1b[0;demo1234",
                "ptk_\x1b]demo1234",
                "\x1b[ptk_demo1234",
            ] {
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
            // Saved prompts also have Markdown blockquote markers (`> `)
            // inserted at the start of quoted lines (`quote_lines`).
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
                (
                    "Bearer \x1b[1m\"\x1b[2mabc\x1b[0m\" no",
                    "Bearer \x1b[1m\"[REDACTED]\x1b[0m\" no",
                ),
                ("Bearer\n\"other-token-123\" no", "Bearer\n\"[REDACTED]\" no"),
                ("Bearer\n\"Issue\" not found", "Bearer\n\"Issue\" not found"),
                (r#"{"a":"Bearer ","b":"not found"}"#, r#"{"a":"Bearer ","b":"not found"}"#),
                // In JSON, and in JSON in that.
                (r#"{"a":"Bearer \"abc\"","b":1}"#, r#"{"a":"Bearer \"[REDACTED]\"","b":1}"#),
                (
                    r#""{\"a\":\"Bearer \\\"abc\\\"\"}""#,
                    r#""{\"a\":\"Bearer \\\"[REDACTED]\\\"\"}""#,
                ),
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
            let total = PARTS.len().pow(4);
            let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
            let shown_whole: usize = std::thread::scope(|scope| {
                let handles: Vec<_> = (0..workers)
                    .map(|worker| {
                        scope.spawn(move || {
                            let mut count = 0usize;
                            for at in (worker * 7..total).step_by(7 * workers) {
                                let part = |place| PARTS[at / PARTS.len().pow(place) % PARTS.len()];
                                let (word, before, after, token) =
                                    (part(0), part(1), part(2), part(3));
                                let text = format!(
                                    "Bea{word}rer{before} {after}demo-{token}token-12345 no"
                                );
                                let cleaned = redact_with_bearer_tokens(&text, []);
                                for strip in [strip_terminal_escapes, sanitize_issue_text, one_line]
                                {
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
                assert_eq!(
                    redact_with_bearer_tokens(text, secrets.iter().copied()),
                    shown,
                    "{text:?}"
                );
            }
        }

        #[test]
        fn long_output_does_not_take_long() {
            let start = std::time::Instant::now();
            for text in [
                format!("Bearer {}", "\\".repeat(200_000)),
                "aaaaaaaaaaaaaa1bearer\n".repeat(10_000),
            ] {
                redact_with_bearer_tokens(&text, ["ptk_demo1234"]);
            }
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
            assert_eq!(redact(r"no ptk_\u{1b}[31mdemo1234.", ["ptk_demo1234"]), "no [REDACTED].");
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
                        ' ' => {
                            text.push_str([" ", "\n", "\r\n", "\x1bE", "\u{2028}", "\t"][random(6)])
                        }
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_given_by_a_short_option_is_hidden() {
        for (said, shown) in [
            ("mysql -u deploy -porchid4827", "mysql -u deploy -p…"),
            ("mysql -porchid4827 shop -e 'select 1'", "mysql -p… shop -e 'select 1'"),
            ("+ /usr/bin/mysqldump -p'orchid 4827' shop", "+ /usr/bin/mysqldump -p'…' shop"),
            ("$ mariadb-dump '-porchid 4827' shop", "$ mariadb-dump '-p…' shop"),
            ("docker exec -it db mysql -uroot -porchid4827", "docker exec -it db mysql -uroot -p…"),
            ("sshpass -p orchid4827 ssh -p 22 box", "sshpass -p … ssh -p 22 box"),
            ("sshpass -v -porchid4827 ssh box", "sshpass -v -p… ssh box"),
            ("mongosh -u me -p orchid4827 shop", "mongosh -u me -p … shop"),
            ("redis-cli -h db -a orchid4827 ping", "redis-cli -h db -a … ping"),
            ("docker login -u me -porchid4827 forge.test", "docker login -u me -p… forge.test"),
            ("docker login -u me -p-orchid4827 forge.test", "docker login -u me -p… forge.test"),
            // However the command or the option is written.
            ("\"/usr/bin/mysql\" -porchid4827 shop", "\"/usr/bin/mysql\" -p… shop"),
            ("'/opt/my sql/mysql' -porchid4827", "'/opt/my sql/mysql' -p…"),
            ("mysql \\\n  -u me \\\n  -porchid4827", "mysql \\\n  -u me \\\n  -p…"),
            ("sshpass  -p  orchid4827 ssh box", "sshpass  -p  … ssh box"),
            ("sshpass '-porchid4827' ssh box", "sshpass '-p…' ssh box"),
            ("sshpass -P word -p orchid4827 ssh box", "sshpass -P word -p … ssh box"),
            ("sshpass -p -orchid4827 ssh box", "sshpass -p … ssh box"),
            ("redis-cli -a -orchid4827 ping", "redis-cli -a … ping"),
            ("mysql -p\"orchid 4827\" shop", "mysql -p\"…\" shop"),
            ("mysql -porchid\\river4827 shop", "mysql -p… shop"),
            ("mysql -porchid\\ 4827 shop", "mysql -p… shop"),
            ("6\" wide; mysql -p\"orchid4827\" shop", "6\" wide; mysql -p\"…\" shop"),
            ("ssh db 'mysql -p\"orchid 4827\" a'", "ssh db 'mysql -p\"…\" a'"),
            ("mysql < in.sql -porchid4827 2>&1", "mysql < in.sql -p… 2>&1"),
            // What could be another command's option is not, if there is none.
            ("mysql -p3306:3306 shop", "mysql -p… shop"),
            ("redis-cli -a thread ping", "redis-cli -a … ping"),
            // What it is given by another command, or gives to one.
            ("mysql -h `hostname` -porchid4827", "mysql -h `hostname` -p…"),
            ("echo `mysql -porchid4827` -p4827x", "echo `mysql -p…` -p4827x"),
            (
                "mysql --database=$(mysql -porchid4827 -Nse 'select 1') -porchid4827",
                "mysql --database=$(mysql -p… -Nse 'select 1') -p…",
            ),
            (
                "mysql -e \"$(mysql -p\"orchid 4827\" -N)\" -porchid4827",
                "mysql -e \"$(mysql -p\"…\" -N)\" -p…",
            ),
            ("mysql -e 'system mysql -porchid4827'", "mysql -e 'system mysql -p…'"),
            ("mysql $(a mysql -porchid4827", "mysql $(a mysql -p…"),
            // A password, or what comes before it, can have several lines.
            ("mysql -p'orchid\n4827-lilac' shop", "mysql -p'…' shop"),
            ("mysql -p'orchid 4827\nnext", "mysql -p'…\nnext"),
            ("redis-cli -a 'orchid\n4827' ping", "redis-cli -a '…' ping"),
            ("mysql '-porchid\n4827-lilac' shop", "mysql '-p…' shop"),
            ("mysql -p'orchid\n4827-lilac'>result", "mysql -p'…'>result"),
            ("mysql -e 'select 1;\nselect 2' -porchid4827", "mysql -e 'select 1;\nselect 2' -p…"),
            ("mysql -h $( (hostname) ) -porchid4827", "mysql -h $( (hostname) ) -p…"),
            ("mysql -porchid4827/mysql shop", "mysql -p… shop"),
            ("mysql -p'first4827!' && mysql -p'!second4827'", "mysql -p'…' && mysql -p'…'"),
            (
                "echo \"Then use mysql -u root -porchid4827 to log in\"",
                "echo \"Then use mysql -u root -p… to log in\"",
            ),
            (
                "ssh db 'sudo -u update mysql -porchid4827 shop'",
                "ssh db 'sudo -u update mysql -p… shop'",
            ),
            // Quotes around a part of it, also without the second one.
            ("redis-cli -a x\"orchid4827", "redis-cli -a …"),
            ("mysql -porchid\"4827-lilac", "mysql -p…"),
            ("mysql -porchid\\\"4827 ; ssh -p2222 box", "mysql -p… ; ssh -p2222 box"),
            ("redis-cli -a pass'word with 4827' ping", "redis-cli -a … ping"),
            ("mysql '-p'orchid4827 shop", "mysql '-p'… shop"),
            ("mysql '-p'orchid'4827 x' shop", "mysql '-p'… shop"),
            ("mysql --where='a\nb' -porchid4827", "mysql --where='a\nb' -p…"),
            ("mysql -p'${ORCHID_4827}'\"\" shop", "mysql -p'…'\"\" shop"),
            ("redis-cli -a '''${ORCHID_4827}' ping", "redis-cli -a '''…' ping"),
            ("ssh db 'update mysql stock -porchid4827'", "ssh db 'update mysql stock -p…'"),
            (
                "sh -c 'update() { \"$@\"; }; update mysql shop -porchid4827'",
                "sh -c 'update() { \"$@\"; }; update mysql shop -p…'",
            ),
            ("mysql '-p''${ORCHID_4827}' shop", "mysql '-p''…' shop"),
            (
                "sh -c 'update() { \"$@\"; }; update mysql shop \"-porchid4827\"; echo set done'",
                "sh -c 'update() { \"$@\"; }; update mysql shop \"-p…\"; echo set done'",
            ),
            // What another shell is given, with quotes of its own.
            (
                r"ssh db 'mysql -p'\''orchid 4827'\'' shop' && ssh -p2222 box",
                r"ssh db 'mysql -p'\''…'\'' shop' && ssh -p2222 box",
            ),
            (
                r"ssh db ''\''/usr/bin/mysql'\'' -porchid\ 4827 shop'",
                r"ssh db ''\''/usr/bin/mysql'\'' -p… shop'",
            ),
            ("sh -c \"mysql -p'orchid\n\\\"4827' shop\"", "sh -c \"mysql -p'…' shop\""),
            (
                "a 6\" screen\nssh db 'mysql -p\"orchid\n4827\" shop'",
                "a 6\" screen\nssh db 'mysql -p\"…\" shop'",
            ),
            (r"redis-cli -a 'orchid4827'\''' ; ssh -p2222 box", "redis-cli -a … ; ssh -p2222 box"),
            // One before it with a quote that is no quote, or of another command.
            (
                "mysql as the app's user:\nmysql -u app -p'orchid4827' shop",
                "mysql as the app's user:\nmysql -u app -p'…' shop",
            ),
            (
                "mysql as the app's user: mysql -u app -p'orchid4827' shop",
                "mysql as the app's user: mysql -u app -p'…' shop",
            ),
            (
                "mysql on a 6\" screen\nmysql -p\"orchid4827\" shop",
                "mysql on a 6\" screen\nmysql -p\"…\" shop",
            ),
            ("docker run alpine true\nmysql -p3306:3306", "docker run alpine true\nmysql -p…"),
            // What a shell would run is not in single quotes, or only a part of it.
            ("mysql -p'`orchid4827' shop", "mysql -p'…' shop"),
            ("redis-cli -a '`orchid4827`' ping", "redis-cli -a '…' ping"),
            ("mysql -p`cat x`orchid4827 shop", "mysql -p… shop"),
            ("mysql -u mysql -porchid4827", "mysql -u mysql -p…"),
            ("mysql <input.sql\u{a0}-x -porchid4827", "mysql <input.sql\u{a0}-x -p…"),
            // Each command on a line, and no other.
            (
                "sshpass -p first4827 ssh a && sshpass -p second4827 ssh b",
                "sshpass -p … ssh a && sshpass -p … ssh b",
            ),
            (
                "mysql -porchid4827 && ssh -p2222 box; mysql -porchid4827",
                "mysql -p… && ssh -p2222 box; mysql -p…",
            ),
        ] {
            assert_eq!(without_secrets_in_plain_output(said), shown);
        }
        let long = format!("mysql -h $(printf db{}) -porchid4827", " ".repeat(9000));
        assert!(!without_secrets_in_plain_output(&long).contains("4827"));
        let many = format!("mysql {}; mysql -porchid4827", "-u \"mysql\" ".repeat(300));
        assert!(!without_secrets_in_plain_output(&many).contains("4827"));
        // `ssh`'s whole command can be one argument, also of more than one line.
        let nested = without_secrets_in_plain_output("ssh db \"mysql -porchid4827 shop\"\nnext");
        assert!(!nested.contains("4827") && nested.ends_with("\nnext"), "{nested}");
        for kept in [
            // With a space it names a database, and asks for the password.
            "mysql -u deploy -p shop",
            "mysql -u deploy -p",
            "mysql -u deploy -p<password> shop",
            "mysql -p${MYSQL_PASSWORD} shop",
            "docker run --name mysql -p3306:3306 mysql",
            "docker run --name mongo -p 127.0.0.1:27017:27017 mongo",
            "sshpass -e ssh -p 2222 box",
            "cc main.c -L /usr/lib/mysql -pthread -lmysqlclient",
            "redis-cli -p 6379 ping",
            "mongosh -p",
            "mkdir -parents mysql",
            "mysql --version && ssh -p2222 box",
            "mysql --version; printf '%s\\n' -preview",
            "ssh db \"mysql --version\" -p2222",
            "mysql -p$(cat /run/password) shop",
            "mysql -p`cat /run/password` shop",
            "mysql -p\"$(cat /run/password)\" shop",
            "mysql -e 'SELECT * FROM mysql WHERE msg = \"-preview\"'",
            "psql -c 'SELECT * FROM mysql WHERE amount = -price\nAND active'",
            "psql -c 'UPDATE mysql SET balance = -price WHERE id = 1'",
            "psql -c 'UPDATE mysql /* once - a month */ SET balance = -price WHERE id = 1'",
            "mysql '-p'\"${DB_PASS}\" shop",
            "ssh db \"mysql -p'${DB_PASS}' shop\"",
            "run `mysql -u me`, then `ssh -p2222 box`",
            "[\"mysql -p\", \"x\"]",
            "I don't use mysql -p, as it asks",
        ] {
            assert_eq!(without_secrets_in_plain_output(kept), kept);
        }
    }

    #[test]
    fn a_secret_is_not_in_part_of_a_name_or_in_the_name_beside_it() {
        for (paths, what) in [
            (
                ["/srv/outer/--password orchid-4827", "/srv/outer/retry-orchid-4827"],
                "told by a name",
            ),
            (["/srv/job --password 'stage/orchid-4827'", "/srv/stage/orchid-4827"], "cut in two"),
            (["/srv/outer/deploy_ptk_example4827", "/srv/outer/x-ptk_example4827"], "joined"),
            (["/srv/deploy_ghp_0123456789abcdef4827_retry", "/srv/a"], "joined at both ends"),
        ] {
            let names = names_without_secrets(&paths);
            assert!(!names.contains("4827"), "{what}: {names}");
        }
        assert_eq!(names_without_secrets(&["/srv/my_task", "/srv/a-b_c/x_y-z"]), "my_task, x_y-z");
    }

    #[test]
    fn names_shown_together_do_not_give_each_other_away() {
        let both = ["/srv/PASSWORD=orchid-4827", "/srv/orchid-4827"];
        assert!(!names_without_secrets(&both).contains("4827"));
        let named = ["PASSWORD=orchid-4827", "retry orchid-4827", "a/b"];
        let told = SharedSecrets::told_in(&named);
        let each = named.map(|name| told.hide_in_name(name));
        assert!(each.iter().all(|name| !name.contains("4827")), "{each:?}");
        assert!(each[1].starts_with("retry ") && each[2] == "a/b", "{each:?}");
        // The start of a name is the start of what is shown.
        let flag = names_without_secrets(&["/srv/outer/--password orchid-4827"]);
        assert!(!flag.contains("4827"), "{flag}");
        // A folder above is not shown in the place of a name.
        let paths = ["/srv/https:/alice:%2Fnotes-4827@forge/job", "/srv/customer/notes-4827"];
        let names = names_without_secrets(&paths);
        assert!(!names.contains("customer"), "{names}");
    }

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
            (
                "Authorization: Bearer demo-token-12345 https://example.test/v1",
                "Authorization: Bearer …",
            ),
            (
                "curl -H 'Authorization: Basic dXNlcjpwYXNz' https://example.test/v1",
                "curl -H 'Authorization: Basic …' https://example.test/v1",
            ),
            (
                "https://example.test/Authorization: Bearer demo-token-12345",
                "https://example.test/Authorization: Bearer …",
            ),
            (
                "https://example.test/Authorization: Basic dXNlcjpwYXNz",
                "https://example.test/Authorization: Basic …",
            ),
            (
                "https://example.test/Authorization:%20Basic%20dXNlcjpwYXNz",
                "https://example.test/…",
            ),
            ("https://example.test/ptk_readonly", "https://example.test/…"),
            ("https://example.test/NPM_TOKEN=demo-secret", "https://example.test/NPM_TOKEN=…"),
            (
                "https://example.test/docs Authorization: Basic YWJj/ZGVm",
                "https://example.test/docs Authorization: Basic …",
            ),
            (
                "https://example.test/Authorization: Basic dXNl/cjpwYXNz",
                "https://example.test/Authorization: Basic …",
            ),
            ("https://example.test/Authorization%3A%20Basic%20YWJj/ZGVm", "https://example.test/…"),
            (
                "https://example.test/NPM_TOKEN=orchidsecret/orchidsecret",
                "https://example.test/NPM_TOKEN=…/…",
            ),
            (
                "https://example.test/api_key=demo-pass/demo-pass",
                "https://example.test/api_key=…/…",
            ),
            (
                "https://site.test/guides/%7B%22api_key%22%3A%22sample%22%7D/index",
                "https://site.test/guides/…/index",
            ),
            (
                "https://outer.test/docs/'token':'violetsecret'/X-Api-Key:orchidsecret",
                "https://outer.test/docs/'token':'…'/X-Api-Key:…",
            ),
            (
                "https://outer.test/docs/'token':'violetsecret'/https://alice:orchid@inner.test/a",
                "https://outer.test/docs/'token':'…'/https://inner.test/a",
            ),
            ("https://example.test/docs/api_key=true", "https://example.test/docs/api_key=true"),
        ] {
            assert_eq!(page_without_secrets(url), shown, "{url}");
        }
    }

    #[test]
    fn non_address_secrets_are_redacted_while_keeping_failure_context() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
        let ghp = "ghp_0123456789abcdef0123456789abcdef0123";
        let npm_tok = "npm_0123456789abcdef0123456789abcdef0123";
        let cases: &[(&str, &str)] = &[
            // HTTP Authorization, Proxy-Authorization, Cookie, and secret headers
            ("Authorization: Bearer demo-token-12345", "Authorization: Bearer …"),
            ("> Authorization: Bearer demo-token-12345", "> Authorization: Bearer …"),
            ("> Authorization: Basic dXNlcjpwYXNz", "> Authorization: Basic …"),
            ("> Authorization: Token demo-token-12345", "> Authorization: Token …"),
            (
                "> Authorization: Digest username=\"Mufasa\", response=\"6629fae49393a05397450978507c4ef1\"",
                "> Authorization: Digest …",
            ),
            (
                "> Authorization: AWS4-HMAC-SHA256 Credential=AKIA0123456789ABCDEF/20261230/us-east-1/s3/aws4_request, Signature=abcdef",
                "> Authorization: AWS4-HMAC-SHA256 …",
            ),
            ("> Authorization: raw-api-key-12345", "> Authorization: …"),
            ("Proxy-Authorization: Basic dXNlcjpwYXNz", "Proxy-Authorization: Basic …"),
            ("> Cookie: session=abc123; csrf=xyz", "> Cookie: …"),
            ("< Set-Cookie: session=abc123; HttpOnly; Path=/", "< Set-Cookie: …"),
            ("> X-Api-Key: secret-key-12345", "> X-Api-Key: …"),
            ("> Private-Token: demo-token-12345", "> Private-Token: …"),
            ("> X-Auth-Token: demo-token-12345", "> X-Auth-Token: …"),
            ("> X-Amz-Security-Token: demo-token-12345", "> X-Amz-Security-Token: …"),
            (
                "+ curl -v -H 'Authorization: Bearer demo-token-12345' https://api.example/v1",
                "+ curl -v -H 'Authorization: Bearer …' https://api.example/v1",
            ),
            (
                "+ curl -v -H \"Authorization: Basic dXNlcjpwYXNz\" https://api.example/v1",
                "+ curl -v -H \"Authorization: Basic …\" https://api.example/v1",
            ),
            (
                "+ curl -H 'X-Api-Key: demo-key-123' https://api.example/v1",
                "+ curl -H 'X-Api-Key: …' https://api.example/v1",
            ),
            (
                "+ curl -H 'apikey: demo-key-123' https://api.example/v1",
                "+ curl -H 'apikey: …' https://api.example/v1",
            ),
            (
                "+ curl -H 'x_api_key: demo-key-123' https://api.example/v1",
                "+ curl -H 'x_api_key: …' https://api.example/v1",
            ),
            ("proxy_authorization: Basic dXNlcjpwYXNz", "proxy_authorization: Basic …"),
            ("Authorization=Basic dXNlcjpwYXNz", "Authorization=Basic …"),
            ("Authorization=Basic dXNlcjpwYXNz failed", "Authorization=Basic … failed"),
            ("Proxy-Authorization=Basic dXNlcjpwYXNz", "Proxy-Authorization=Basic …"),
            ("Authorization=Bearer demo-token-12345", "Authorization=Bearer …"),
            ("Authorization=DPoP sample-access-value", "Authorization=DPoP …"),
            ("Authorization=CustomScheme sample-access-value", "Authorization=… …"),
            ("Authorization=CustomScheme sample-access-value failed", "Authorization=… … failed"),
            (
                "Authorization=CustomScheme sample-access-value\nretry sample-access-value",
                "Authorization=… …\nretry …",
            ),
            (
                "+ Authorization=orchidsecret curl\n+ retry orchidsecret",
                "+ Authorization=… curl\n+ retry …",
            ),
            (
                "Authorization=Custom YWJjZA== rejected because the account expired",
                "Authorization=… … rejected because the account expired",
            ),
            (
                "request rejected: Authorization=orchid status=403 upstream refused the request",
                "request rejected: Authorization=… status=403 upstream refused the request",
            ),
            ("Authorization=MAC id=\"h480djs93hd8\", mac=\"xyz123\"", "Authorization=MAC …"),
            ("Authorization=Basic\n  dXNlcjpwYXNz", "Authorization=Basic\n  …"),
            ("Authorization=Basic\nnext", "Authorization=Basic\nnext"),
            ("AUTHORIZATION=\"Token none\"", "AUTHORIZATION=\"Token …\""),
            ("AUTHORIZATION=Token true", "AUTHORIZATION=Token …"),
            ("X-Api-Key: 'team''privatepart'", "X-Api-Key: '…'"),
            ("X-Api-Key: 'part1' part2", "X-Api-Key: …"),
            ("Authorization=\"Basic dXNlcjpwYXNz\"", "Authorization=\"Basic …\""),
            (
                "Authorization=Digest username=\"Mufasa\", response=\"6629fae49393a05397450978507c4ef1\"",
                "Authorization=Digest …",
            ),
            ("AUTHORIZATION=Basic dXNlcjpwYXNz", "AUTHORIZATION=Basic …"),
            ("Authorization=Bearer ", "Authorization=Bearer "),
            // Empty auth scheme stays visible so an unset variable is obvious
            ("> Authorization: Bearer ", "> Authorization: Bearer "),
            (r#"{"Authorization":"Bearer "}"#, r#"{"Authorization":"Bearer "}"#),
            // Standalone Bearer tokens (quotes, color codes, multi-line)
            ("Bearer demo-token-12345", "Bearer …"),
            ("Bearer \"demo-token-12345\" failed", "Bearer \"…\" failed"),
            ("Bearer 'demo-token-12345', failed", "Bearer '…', failed"),
            ("Bea\x1b[0mrer demo-token-12345 failed", "Bea\x1b[0mrer … failed"),
            ("Bea\nrer demo-token-12345 failed", "Bea\nrer … failed"),
            ("\x1b[Bearer abc\x1b[3\n1mdef no", "\x1b[Bearer … no"),
            (
                "\x1b[1mBearer\x1b[0m \x1b[31mdemo-token-12345\x1b[0m failed",
                "\x1b[1mBearer\x1b[0m \x1b[31m…\x1b[0m failed",
            ),
            (
                "Bearer \x1b[1m\"\x1b[2mabc\x1b[0m\" failed",
                "Bearer \x1b[1m\"\x1b[2m…\x1b[0m\" failed",
            ),
            ("Bearer \x1b[abcdef failed", "Bearer … failed"),
            ("Bearer\nabcdefgh1234\nijklmnop5678\nfailed", "Bearer\n…\nfailed"),
            // Environment variable and key-value assignments (env, set -x, .npmrc, CLI flags, TOML)
            ("NPM_TOKEN=demo-token-12345", "NPM_TOKEN=…"),
            ("+ export NPM_TOKEN=demo-token-12345", "+ export NPM_TOKEN=…"),
            ("+ NPM_TOKEN=demo-token-12345 npm install", "+ NPM_TOKEN=… npm install"),
            ("+ export 'NPM_TOKEN=demo token 12345'", "+ export 'NPM_TOKEN=…'"),
            ("+ export 'NPM_TOKEN=a'\\''b' next", "+ export 'NPM_TOKEN=…' next"),
            ("+ NPM_TOKEN='demo token 12345' npm install", "+ NPM_TOKEN='…' npm install"),
            ("+ NPM_TOKEN='a'\\''b' npm install", "+ NPM_TOKEN='…' npm install"),
            ("+ NPM_TOKEN=$'demo\\ntoken' npm install", "+ NPM_TOKEN=$'…' npm install"),
            (r"+ NPM_TOKEN=demo\ secret npm install", "+ NPM_TOKEN=… npm install"),
            ("CLIENT_SECRET=\"sample word\"", "CLIENT_SECRET=\"…\""),
            (
                "AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                "AWS_SECRET_ACCESS_KEY=…",
            ),
            ("DATABASE_PASSWORD=s3cret", "DATABASE_PASSWORD=…"),
            ("SSH_PASSPHRASE=s3cret", "SSH_PASSPHRASE=…"),
            ("SECRET_KEY_BASE=deadbeef12345678", "SECRET_KEY_BASE=…"),
            ("api_key = \"demo-123\"", "api_key = \"…\""),
            ("--api-key=demo-123 --verbose", "--api-key=… --verbose"),
            ("a=1&access_token=demo-123&b=2", "a=1&access_token=…&b=2"),
            (
                "//registry.npmjs.org/:_authToken=npm_0123456789abcdef0123456789abcdef0123",
                "//registry.npmjs.org/:_authToken=…",
            ),
            ("//private.registry.test/:_auth=dXNlcjpwYXNz", "//private.registry.test/:_auth=…"),
            // Colored / split assignments and malformed CSI at start of secret
            (
                "\x1b[32mNPM_TOKEN\x1b[0m=\x1b[33mdemo-token-12345\x1b[0m",
                "\x1b[32mNPM_TOKEN\x1b[0m=\x1b[33m…\x1b[0m",
            ),
            ("NPM_\x1b[31mTOKEN\x1b[0m=demo-token-12345", "NPM_\x1b[31mTOKEN\x1b[0m=…"),
            ("NPM_\x1b[31mTOKEN=\x1b[demo-token-12345", "NPM_\x1b[31mTOKEN=…"),
            ("Au\x1b[31mthorization: Basic \x1b[dXNlcjpwYXNz", "Au\x1b[31mthorization: Basic …"),
            ("+ NPM_TOKEN=abc\x1b]0;a title\x07def next", "+ NPM_TOKEN=… next"),
            ("Bearer abc\x1b]0;a title\x07def next", "Bearer … next"),
            ("+ NPM_TOKEN=abc'def next", "+ NPM_TOKEN=… next"),
            ("+ NPM_TOKEN=abc\"def next", "+ NPM_TOKEN=… next"),
            ("echo 'error: NPM_TOKEN=demo'", "echo 'error: NPM_TOKEN=…'"),
            (
                r#"{"msg":"NPM_TOKEN=\"demo token 12345\" failed"}"#,
                r#"{"msg":"NPM_TOKEN=\"…\" failed"}"#,
            ),
            (r#"{"msg":"error: NPM_TOKEN=demo-token-12345"}"#, r#"{"msg":"error: NPM_TOKEN=…"}"#),
            // JSON and nested JSON fields
            (
                r#"{"headers":{"Authorization":"Bearer demo-token-12345","Accept":"*/*"}}"#,
                r#"{"headers":{"Authorization":"Bearer …","Accept":"*/*"}}"#,
            ),
            (
                r#"{"npm_token":"demo-token-12345","apiKey":"secret-123","ok":false}"#,
                r#"{"npm_token":"…","apiKey":"…","ok":false}"#,
            ),
            (
                r#""{\"Authorization\":\"Basic dXNlcjpwYXNz\",\"npm_token\":\"demo-123\"}""#,
                r#""{\"Authorization\":\"Basic …\",\"npm_token\":\"…\"}""#,
            ),
            (
                r#"{"log":"> Authorization: Bearer demo-123\n> Host: api.example"}"#,
                r#"{"log":"> Authorization: Bearer …\n> Host: api.example"}"#,
            ),
            (
                r#"{"a":"line1\nAuthorization: Bearer demo-123","b":"ok"}"#,
                r#"{"a":"line1\nAuthorization: Bearer …","b":"ok"}"#,
            ),
            // Well-known token prefixes & JWTs
            ("failed with AKIA0123456789ABCDEF in aws", "failed with … in aws"),
            ("key sk-ant-api03-abcdef1234567890 rejected", "key … rejected"),
            ("key sk-proj-abcdef1234567890 rejected", "key … rejected"),
            ("key sk_live_0123456789abcdef0123 rejected", "key … rejected"),
            ("token xoxb-1234567890-abcdef123456 rejected", "token … rejected"),
            ("token lin_api_0123456789abcdef0123 rejected", "token … rejected"),
            ("token ptk_demo1234 rejected", "token … rejected"),
            ("token glpat-Ab1234567890 rejected", "token … rejected"),
            ("token github_pat_11ABCDEF0123456789 rejected", "token … rejected"),
            ("token pypi-AgEIcHlwaS5vcmc1234567890 rejected", "token … rejected"),
            (
                "checked out at /tmp/build-ghp_0123456789abcdef0123456789abcdef0123",
                "checked out at /tmp/build-…",
            ),
            (
                "identifier my_ghp_0123456789abcdef0123456789abcdef0123 stays",
                "identifier my_ghp_0123456789abcdef0123456789abcdef0123 stays",
            ),
            // Interaction with URLs (address + non-address on the same line)
            ("https://user:token=foo@forge.test/app.git", "https://…@forge.test/app.git"),
            ("https://user:Bearer secret@forge.test/app.git", "https://…@forge.test/app.git"),
            (
                "GET https://api.example/v1 failed; NPM_TOKEN=part1@part2",
                "GET https://api.example/v1 failed; NPM_TOKEN=…",
            ),
            (
                "https://user:s3cret@forge.test/app.git; Authorization: Bearer part1@part2",
                "https://…@forge.test/app.git; Authorization: Bearer …",
            ),
            (
                "DATABASE_URL=postgres://admin:s3cret@db.example/app?sslmode=require",
                "DATABASE_URL=postgres://…@db.example/app?…",
            ),
            (
                "TOKEN_URL=https://api.example/oauth/token?client_secret=abc",
                "TOKEN_URL=https://api.example/oauth/token?…",
            ),
            (
                r#"{"url":"https:\/\/build:s3cret@forge.test\/app.git","auth":"Bearer demo-token-12345"}"#,
                r#"{"url":"https://…@forge.test/app.git","auth":"Bearer …"}"#,
            ),
            (
                r#"{"url":"https:\/\/user:token=foo@forge.test\/app.git"}"#,
                r#"{"url":"https://…@forge.test/app.git"}"#,
            ),
            (
                r#"{"a":"ssh:\/\/a.test","b":"NPM_TOKEN=part1@part2"}"#,
                r#"{"a":"ssh:\/\/a.test","b":"NPM_TOKEN=…"}"#,
            ),
            // Multiline JSON fields, numeric JSON tokens, structured header arrays,
            // header values starting with `//`, multiline quoted assignments,
            // short wrapped Bearer tails, and escaped non-ASCII characters.
            ("{\"client_secret\":\n\"demo-pass\"}", "{\"client_secret\":\n\"…\"}"),
            (r#"{"token":834792}"#, r#"{"token":…}"#),
            (r#"{"Cookie":["sid=sample-session","theme=dark"]}"#, r#"{"Cookie":["…","…"]}"#),
            (
                r#"{"Authorization":["Bearer demo-token-12345","Basic dXNlcjpwYXNz"]}"#,
                r#"{"Authorization":["Bearer …","Basic …"]}"#,
            ),
            ("X-Api-Key: //abc123xyz", "X-Api-Key: …"),
            ("PASSWORD='first\nsecond'", "PASSWORD='…'"),
            ("+ export 'CLIENT_SECRET=first line\nsecond line'", "+ export 'CLIENT_SECRET=…'"),
            ("PASSWORD=\"first\nsecond\"", "PASSWORD=\"…\""),
            ("Bearer abcdefgh1234\nZ9q\n", "Bearer …\n"),
            ("+ API_KEY=café\\été next", "+ API_KEY=… next"),
            ("+ API_KEY='café'\\été next", "+ API_KEY=… next"),
            // Space-separated CLI flags & command arguments in `set -x` traces (F2)
            (
                "+ npm config set //registry.npmjs.org/:_authToken demo-token-12345",
                "+ npm config set //registry.npmjs.org/:_authToken …",
            ),
            ("+ some-cli --token demo-token-12345 --verbose", "+ some-cli --token … --verbose"),
            ("+ some-cli --api-key 'my secret key' run", "+ some-cli --api-key '…' run"),
            (
                "+ docker login -u alice -p s3cret registry.example",
                "+ docker login -u alice -p … registry.example",
            ),
            ("+ curl -u alice:s3cret https://api.example/v1", "+ curl -u … https://api.example/v1"),
            (
                "+ curl -ualice:demo-pass https://forge.test/api",
                "+ curl -u… https://forge.test/api",
            ),
            (
                "+ curl -s -u'alice:my secret' https://forge.test/api",
                "+ curl -s -u'…' https://forge.test/api",
            ),
            (
                "+ curl -u\"alice:my secret\" https://forge.test/api",
                "+ curl -u\"…\" https://forge.test/api",
            ),
            ("+ curl -u:demo-pass https://forge.test/api", "+ curl -u… https://forge.test/api"),
            ("+ curl -u-pass:123 https://forge.test/api", "+ curl -u… https://forge.test/api"),
            (
                "+ curl '-ualice:demo pass' https://forge.test/api",
                "+ curl '-u…' https://forge.test/api",
            ),
            (
                "+ curl \"-ualice:demo pass\" https://forge.test/api",
                "+ curl \"-u…\" https://forge.test/api",
            ),
            (
                "+ curl $'-ualice:demo pass' https://forge.test/api",
                "+ curl $'-u…' https://forge.test/api",
            ),
            (
                r"+ curl '-ualice:a'\''b' https://forge.test/api",
                "+ curl '-u…' https://forge.test/api",
            ),
            (
                "+ curl '--user=alice:demo pass' https://forge.test/api",
                "+ curl '--user=…' https://forge.test/api",
            ),
            (
                "+ curl -sualice:demo-pass https://forge.test/api",
                "+ curl -su… https://forge.test/api",
            ),
            (
                "+ curl '-sualice:demo pass' https://forge.test/api",
                "+ curl '-su…' https://forge.test/api",
            ),
            (
                "+ curl -fsSu alice:demo-pass https://forge.test/api",
                "+ curl -fsSu … https://forge.test/api",
            ),
            (
                "+ curl --user 'alice:my secret' https://api.example/v1",
                "+ curl --user '…' https://api.example/v1",
            ),
            // Raw `env` lines with spaces, punctuation, or leading `=` (F3, F10, F13)
            ("DATABASE_PASSWORD=Xy7&kP2;q9", "DATABASE_PASSWORD=…"),
            ("SMTP_PASSWORD=correct horse", "SMTP_PASSWORD=…"),
            ("DATABASE_PASSWORD=red fox,west", "DATABASE_PASSWORD=…"),
            ("DATABASE_PASSWORD==temporary-pass", "DATABASE_PASSWORD=…"),
            ("+ export DATABASE_PASSWORD==temporary-pass", "+ export DATABASE_PASSWORD=…"),
            // Literal passwords resembling `$var`, `yes`, or `1` (F4)
            ("PASSWORD=$buildpass", "PASSWORD=…"),
            ("PASSWORD=yes", "PASSWORD=…"),
            ("PASSWORD=1", "PASSWORD=…"),
            // Single-label internal URL before `PASSWORD=a@b` (F5)
            (
                "GET http://registry/pkg failed PASSWORD=build@private",
                "GET http://registry/pkg failed PASSWORD=…",
            ),
            // Second bare copy of an extracted secret in the same trace (F6)
            (
                "++ get-password\n+ PASSWORD=demo-pass\n+ authenticate demo-pass",
                "++ get-password\n+ PASSWORD=…\n+ authenticate …",
            ),
            // Qualified short secret suffixes (`PASS`, `PWD`, `PAT`, `AUTH`) (F7)
            ("DB_PASS=s3cret", "DB_PASS=…"),
            ("SMTP_PASS=s3cret", "SMTP_PASS=…"),
            ("MYSQL_PWD=s3cret", "MYSQL_PWD=…"),
            ("GH_PAT=demo-pat-123", "GH_PAT=…"),
            ("AZURE_DEVOPS_EXT_PAT=demo-pat-123", "AZURE_DEVOPS_EXT_PAT=…"),
            ("BASIC_AUTH=user:pass", "BASIC_AUTH=…"),
            // Indented YAML / config `key: value` fields (F8)
            ("      NPM_TOKEN: demo-token-12345", "      NPM_TOKEN: …"),
            ("  password: s3cret", "  password: …"),
            ("  api_key: \"demo-123\"", "  api_key: \"…\""),
            ("  - client_secret: demo-123", "  - client_secret: …"),
            // Short-payload and empty-payload JWTs, and letter-only `ptk_` / `hf_` (F11, F12, F14, F15)
            (
                "rejected eyJhbGciOiJIUzI1NiJ9.eyJpIjoxfQ.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
                "rejected …",
            ),
            (
                "rejected eyJhbGciOiJIUzI1NiJ9.e30.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
                "rejected …",
            ),
            ("rejected ptk_readonly from tracker", "rejected … from tracker"),
            // Authorization prose, JSON validation arrays, wrapped Bearer next-line
            // error codes, and unclosed leading quote on an `env` line (F16, F17, F18, F19)
            (
                "Authorization: Bearer demo-token-12345\nTS2307-error failed to resolve module",
                "Authorization: Bearer …\nTS2307-error failed to resolve module",
            ),
            (
                "PASSWORD=\"orchid\nbuild failed: cannot open \"config.toml\"",
                "PASSWORD=…\nbuild failed: cannot open \"config.toml\"",
            ),
        ];
        for &(said, shown) in cases {
            assert_eq!(without_secrets_in_output(said), shown, "in_output: {said:?}");
            assert_eq!(without_secrets_in_output(shown), shown, "idempotent: {shown:?}");
        }
        // Raw JWT, GitHub PAT, npm token, and letter-only Hugging Face token
        let hf_tok = format!("{}{}", "hf_", "abcdefghijklmnopqrstuvwxyzABCDEFGH");
        for tok in [jwt, ghp, npm_tok, hf_tok.as_str()] {
            let line = format!("error: rejected {tok} from registry");
            assert_eq!(without_secrets_in_output(&line), "error: rejected … from registry");
            assert_eq!(without_secrets(&line), "error: rejected … from registry");
        }
    }

    #[test]
    fn pem_private_keys_are_redacted_but_public_keys_and_certs_stay() {
        let whole = "key:\n-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAABG5vbmU=\nQyNTUxOQAAACB\n-----END OPENSSH PRIVATE KEY-----\ndone";
        assert_eq!(
            without_secrets_in_output(whole),
            "key:\n-----BEGIN OPENSSH PRIVATE KEY-----\n…\n-----END OPENSSH PRIVATE KEY-----\ndone"
        );
        let truncated = "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA1234\n5678abcd";
        assert_eq!(without_secrets_in_output(truncated), "-----BEGIN RSA PRIVATE KEY-----\n…");
        let pgp = "-----BEGIN PGP PRIVATE KEY BLOCK-----\nVersion: GnuPG v2\n\nlQOYBGP1234abcd\n=abcd\n-----END PGP PRIVATE KEY BLOCK-----";
        assert_eq!(
            without_secrets_in_output(pgp),
            "-----BEGIN PGP PRIVATE KEY BLOCK-----\n…\n-----END PGP PRIVATE KEY BLOCK-----"
        );
        let pgp_pub = "-----BEGIN PGP PUBLIC KEY BLOCK-----\nmQINBGP1234abcd\n-----END PGP PUBLIC KEY BLOCK-----";
        assert_eq!(without_secrets_in_output(pgp_pub), pgp_pub);
        let public = "-----BEGIN PUBLIC KEY-----\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8A\n-----END PUBLIC KEY-----";
        assert_eq!(without_secrets_in_output(public), public);
        let cert = "-----BEGIN CERTIFICATE-----\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8A\n-----END CERTIFICATE-----";
        assert_eq!(without_secrets_in_output(cert), cert);
    }

    #[test]
    fn benign_failure_messages_are_not_over_redacted() {
        for benign in [
            "SyntaxError: Unexpected token: '}' at line 42",
            "error: missing key: \"dependencies\" in package.json",
            "npm ERR! 401 Unauthorized: missing bearer token",
            "Error: bearer authentication required",
            "Missing bearer\nIssue not found",
            "No bearer\nhttps://example.test/1",
            "No bearer \"not found\"",
            "The Bearer \x1b[0m",
            "MAX_TOKENS=4096",
            "TOKEN_TYPE=Bearer",
            "TOKEN_FILE=/tmp/token.txt",
            "TOKEN_EXPIRES_IN=3600",
            "SSH_AUTH_SOCK=/private/tmp/com.apple.launchd.abc/Listeners",
            "TEMPEST_KEYCHAIN_SERVICE=tempest-pi-env",
            "TEMPEST_AGENT_ENV_NAMES=OPENAI_API_KEY",
            "CACHE_KEY=v1-darwin-arm64",
            "PUBLIC_KEY=ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAA",
            "PRIMARY_KEY=id",
            "PASS=12 FAIL=0",
            "GIT_AUTHOR_NAME=Alice",
            "COOKIE_DOMAIN=.example.com",
            "+ NPM_TOKEN= npm install",
            "NPM_TOKEN=",
            "NPM_TOKEN=\"\"",
            "NPM_TOKEN=''",
            "NPM_TOKEN=\x1b[0m",
            "NPM_TOKEN=$NPM_TOKEN",
            "NPM_TOKEN=${NPM_TOKEN}",
            "HAS_TOKEN=true",
            "REQUIRE_PASSWORD=false",
            "NPM_TOKEN=undefined",
            "if (token == \"expected\") return 1;",
            "X-Request-Id: req-1234567890abcdef",
            "X-RateLimit-Remaining: 42",
            "installing sk-learn and sk-spinner",
            "npm_config_registry=https://registry.npmjs.org/",
            "npm_package_version=1.2.3",
            "api-token: missing",
            "auth-token: not set",
            "Authorization: permission denied for deployment to staging",
            r#"{"errors":{"password":["This field is required."]}}"#,
            "error: --token is required",
            "usage: cli --token <TOKEN>",
            "docker run -u 1000:1000 alpine",
            "git push -u origin main",
            "PWD=/Users/me/repo",
            "OLDPWD=/Users/me",
            "FILE_PAT=*.rs",
            "ENABLE_AUTH=true",
        ] {
            assert_eq!(without_secrets_in_output(benign), benign, "in_output: {benign:?}");
            assert_eq!(without_secrets(benign), benign, "without_secrets: {benign:?}");
        }
    }

    #[test]
    fn json_unicode_escaped_addresses_are_redacted() {
        for (said, shown) in [
            // TEM-180: `\u002f` / `\u002F` slashes in JSON output
            (
                r#"{"url":"https:\u002f\u002fexample.com/build?access_token=demo123"}"#,
                r#"{"url":"https:\u002f\u002fexample.com/build?…"}"#,
            ),
            (
                r#"{"url":"https:\u002f\u002fexample.com/build?sig=demo123"}"#,
                r#"{"url":"https:\u002f\u002fexample.com/build?…"}"#,
            ),
            (
                r#"{"url":"https:\u002F\u002Fexample.com\u002Fbuild?sig=demo123"}"#,
                r#"{"url":"https:\u002F\u002Fexample.com\u002Fbuild?…"}"#,
            ),
            (
                r#"{"url":"https:\/\u002fexample.com/build?sig=demo123"}"#,
                r#"{"url":"https:/\u002fexample.com/build?…"}"#,
            ),
            (
                r#"{"url":"https:\u002f\/example.com/build?sig=demo123"}"#,
                r#"{"url":"https:\u002f\/example.com/build?…"}"#,
            ),
            (
                r#"{"url":"https:\\u002f\\u002fexample.com\\u002fbuild\\u003fsig=demo123"}"#,
                r#"{"url":"https:\\u002f\\u002fexample.com\\u002fbuild\\u003f…"}"#,
            ),
            // Escaped `:` (`\u003a` / `\u003A`)
            (
                r#"{"url":"https\u003a//example.com/build?sig=demo123"}"#,
                r#"{"url":"https\u003a//example.com/build?…"}"#,
            ),
            (
                r#"{"url":"https\u003A\u002F\u002Fexample.com\u002Fbuild\u003Fsig=demo123"}"#,
                r#"{"url":"https\u003A\u002F\u002Fexample.com\u002Fbuild\u003F…"}"#,
            ),
            (
                r#"{"url":"https\\u003a\\u002f\\u002falice\\u003as3cret\\u0040example.test\\u002fapp"}"#,
                r#"{"url":"https\\u003a\\u002f\\u002f…\\u0040example.test\\u002fapp"}"#,
            ),
            // TEM-180 comment: escaped `@` (`\u0040`)
            (r"https:\/\/alice:s3cret\u0040example.test/app", r"https:\/\/…\u0040example.test/app"),
            (r"https://alice:s3cret\u0040example.test/app", r"https://…\u0040example.test/app"),
            (
                r#"{"url":"https:\u002f\u002falice:s3cret\u0040example.test\u002fapp"}"#,
                r#"{"url":"https:\u002f\u002f…\u0040example.test\u002fapp"}"#,
            ),
            (
                r#"{"url":"https:\u002f\u002falice:my pass\u0040example.test\u002fsecret1234567890ab"}"#,
                r#"{"url":"https:\u002f\u002f…\u0040example.test\u002f…"}"#,
            ),
            (
                r#"{"url":"https://alice:my\"pass\u0040example.test/app"}"#,
                r#"{"url":"https://…\u0040example.test/app"}"#,
            ),
            (
                r#"{"url":"https://alice:my\u0022pass\u0040example.test/app"}"#,
                r#"{"url":"https://…\u0040example.test/app"}"#,
            ),
            (
                r"GET https:\/\/me:s3cret \u0040example.test\/app returned 403 while installing \u0040team\/tool",
                r"GET https:\/\/…\u0040example.test\/app returned 403 while installing \u0040team\/tool",
            ),
            (
                r"GET https:\/\/registry.example\/pkg?sig=t0k3n returned 403 while installing \u0040team\/tool",
                r"GET https://registry.example/pkg?… returned 403 while installing \u0040team\/tool",
            ),
            (
                r"GET https:\/\/a.test\/pkg @foo/https:\/\/me:s3cret\u0040b.test\/x",
                r"GET https://…\u0040b.test/x",
            ),
            // Escaped `?`, `#`, and `/` before token segments
            (
                r#"{"url":"https://example.com\u003fsig=demo123"}"#,
                r#"{"url":"https://example.com\u003f…"}"#,
            ),
            (
                r#"{"url":"https://example.com/a\u003fp=1"}"#,
                r#"{"url":"https://example.com/a\u003f…"}"#,
            ),
            (
                r#"{"url":"https://example.com\u0023sig=demo123"}"#,
                r#"{"url":"https://example.com\u0023…"}"#,
            ),
            (
                r#"{"url":"https://example.com/a\u0023p=1"}"#,
                r#"{"url":"https://example.com/a\u0023…"}"#,
            ),
            (
                r#"{"url":"https://example.com\u002fsecret1234567890ab"}"#,
                r#"{"url":"https://example.com\u002f…"}"#,
            ),
            // Single-slash known schemes
            (
                r"/srv/https:\u002falice:s3cret\u0040example.test\u002fapp",
                r"/srv/https:\u002f…\u0040example.test\u002fapp",
            ),
            (
                r"/srv/https\u003a\u002fexample.test\u002fapp\u003ftoken=t0k3n",
                r"/srv/https\u003a\u002fexample.test\u002fapp\u003f…",
            ),
            // HTML-safe JSON escapes (`&`, `<`, `>`, `"`, `'`) — never emit
            // literal `"`, `<`, or `>` that could break JSON or truncate a query,
            // while recognizing closing escapes as address boundaries.
            (
                r#"{"html":"\u003ca href=\u0022https:\u002f\u002fexample.com/build?a=1\u0026sig=demo123\u0022\u003eclick\u003c/a\u003e"}"#,
                r#"{"html":"\u003ca href=\u0022https:\u002f\u002fexample.com/build?…\u0022\u003eclick\u003c/a\u003e"}"#,
            ),
            (
                r#"{"url":"https:\u002f\u002fexample.test/search?q=x\u003ey&sig=demo123"}"#,
                r#"{"url":"https:\u002f\u002fexample.test/search?…"}"#,
            ),
            (
                r#"{"url":"https:\u002f\u002fexample.test/search?q=1\u003e-2&sig=demo123"}"#,
                r#"{"url":"https:\u002f\u002fexample.test/search?…"}"#,
            ),
            (
                r#"{"url":"https:\u002f\u002fexample.test/search?q=\u0022foo\u0022&sig=demo123"}"#,
                r#"{"url":"https:\u002f\u002fexample.test/search?…"}"#,
            ),
            (
                r#"{"html":"\u003ca\u003ehttps:\u002f\u002fexample.com\u002fbuild\u002fa1b2c3d4e5f6a7b8c9d0\u003c/a\u003e"}"#,
                r#"{"html":"\u003ca\u003ehttps:\u002f\u002fexample.com\u002fbuild\u002f…\u003c/a\u003e"}"#,
            ),
            (
                r#"{"msg":"\u003chttps://a.test\u003eNPM_TOKEN=part1@part2"}"#,
                r#"{"msg":"\u003chttps://a.test\u003eNPM_TOKEN=…"}"#,
            ),
            // Short release names and quoted hosts stay visible
            (
                r"https:\u002f\u002fa.test/release2026\u0022",
                r"https:\u002f\u002fa.test/release2026\u0022",
            ),
            (
                r"GET \u0022https:\u002f\u002fa.test\u0022 returned 404 while installing \u0040team/tool",
                r"GET \u0022https:\u002f\u002fa.test\u0022 returned 404 while installing \u0040team/tool",
            ),
            // Nested unclosed address inside a valid outer host
            (r"https://a.test/https://alice:s3cret more \u0040b.test", r"https://…\u0040b.test"),
            (
                r"https://a.test/https://alice:s3cret more \u0040b.test/https://bob:pw2 more \u0040c.test",
                r"https://…\u0040c.test",
            ),
            // Escaped opening delimiter before single-slash or SSH scheme
            (
                r"href=\u0022https\u003a\u002falice:s3cret\u0040example.test/app\u0022",
                r"href=\u0022https\u003a\u002f…\u0040example.test/app\u0022",
            ),
            (
                r"\u003essh:\u002f\u002fbox/srv/a1b2c3d4e5f6a7b8c9d0/app",
                r"\u003essh:\u002f\u002fbox/srv/a1b2c3d4e5f6a7b8c9d0/app",
            ),
            // Escaped apostrophe in path or username does not terminate early,
            // while a trailing escaped apostrophe closes a quoted URL cleanly.
            (
                r"https://example.test/items\u0027,old/a1b2c3d4e5f6a7b8c9d0",
                r"https://example.test/items\u0027,old/…",
            ),
            (
                r#"{"url":"https://example.test/artists/o\u0027,jr/a1b2c3d4e5f6a7b8c9d0"}"#,
                r#"{"url":"https://example.test/artists/o\u0027,jr/…"}"#,
            ),
            (r"https://alice.test\u0027:orchid-7391 more @example.test", "https://…@example.test"),
            (
                r"\u0027https://a.test\u0027 NPM_TOKEN=part1@part2",
                r"\u0027https://a.test\u0027 NPM_TOKEN=…",
            ),
            (
                r"\u0027(endpoint https://a.test)\u0027 NPM_TOKEN=part1@part2",
                r"\u0027(endpoint https://a.test)\u0027 NPM_TOKEN=…",
            ),
            (
                r"href=\u0027https://example.test/?q=1\u0027 title=ok",
                r"href=\u0027https://example.test/?…\u0027 title=ok",
            ),
            (
                r"GET \u0027https://a.test/release2026\u0027",
                r"GET \u0027https://a.test/release2026\u0027",
            ),
            (
                r"GET \u0027https://a.test\u0027 returned 404 while installing @team/tool",
                r"GET \u0027https://a.test\u0027 returned 404 while installing @team/tool",
            ),
            (
                r"GET \u0027https://a.test\u0027, returned 404 while installing @team/tool",
                r"GET \u0027https://a.test\u0027, returned 404 while installing @team/tool",
            ),
            (r"GET 'https://a.test/abcdefgh123456\u0027!'", "GET 'https://a.test/…'"),
            (r"https://alice.test\u0027:!! blue orchid @example.test", "https://…@example.test"),
            (r"https://sam:p@a.test\u0027\u0027 cedar @example.test", "https://…@example.test"),
            (
                r#"{"url":"https://a.test/users/o\u0027?!!$$"}"#,
                r#"{"url":"https://a.test/users/o\u0027?…"}"#,
            ),
            (
                r"https://a.test/search?filter=\u0022owner\u0022:private-account",
                "https://a.test/search?…",
            ),
            (
                r#"{"url":"https://a.test/search?q={\u0022id\u0022:739104}"}"#,
                r#"{"url":"https://a.test/search?…"}"#,
            ),
            (
                r#"{"url":"https://a.test/search?q={\u0022a\u0022:\u0022secret\u0022,\u0022b\u0022:\u0022secret2\u0022}"}"#,
                r#"{"url":"https://a.test/search?…"}"#,
            ),
            (
                r"https://a.test/search?q=\u0022\u0022&customer=private-account",
                "https://a.test/search?…",
            ),
            (
                r#"{"url":"https://example.test/search?q=\u0022\u0022&pin=739104"}"#,
                r#"{"url":"https://example.test/search?…"}"#,
            ),
            (
                r#"{"url":"https://example.test/search?q=\u0022\u003e\u0022&pin=739104"}"#,
                r#"{"url":"https://example.test/search?…"}"#,
            ),
            // Nested full JSON decoding and ANSI control stripping in decoded views
            (
                r"h\\u0074tps\\u003a\\u002fuser:pass\\u0040host",
                r"h\\u0074tps\\u003a\\u002f…\\u0040host",
            ),
            (
                r"\\u0068ttps\\u003a\\u002fexample.test/build?pin=739104",
                r"\\u0068ttps\\u003a\\u002fexample.test/build?…",
            ),
            (
                "https\x1b[0m\\u003a\\u002fuser:pass\\u0040host",
                "https\x1b[0m\\u003a\\u002f…\\u0040host",
            ),
            // Deferred query secret repeated bare, JSON-escaped, or in another
            // address, without overwriting a URL scheme prefix, while bare
            // repeats of ordinary URL/scheme-shaped passwords (including those
            // with queries) are still redacted completely
            (
                "https\\u003a\\u002f\\u002fexample.test/?access_token=demo-pass\nretrying with demo-pass",
                "https\\u003a\\u002f\\u002fexample.test/?…\nretrying with …",
            ),
            (
                "https://a.test/?access_token=demo-pass\nhttps://b.test/demo-pass",
                "https://a.test/?…\nhttps://b.test/…",
            ),
            (
                r#"{"url":"https:\u002f\u002fa.test/?access_token=demo/pass","echo":"demo\u002fpass"}"#,
                r#"{"url":"https:\u002f\u002fa.test/?…","echo":"…"}"#,
            ),
            ("https://alice:s3cret@a.test/?token=https://", "https://…@a.test/?…"),
            (
                "PASSWORD=https://private.example/invite\nretrying with https://private.example/invite",
                "PASSWORD=…\nretrying with …",
            ),
            (
                "PASSWORD=https://private.example/invite?code=orchid\nretrying with https://private.example/invite?code=orchid",
                "PASSWORD=…\nretrying with …",
            ),
            (
                "PASSWORD=build-42\nopening build-42://example.test",
                "PASSWORD=…\nopening …://example.test",
            ),
            (
                r"https\u003a\u002f\u002fuser\u003atoken=foo@forge.test/app",
                r"https\u003a\u002f\u002f…@forge.test/app",
            ),
            (
                r"ssh:\u002f\u002fa.test https:\u002f\u002fb.test\u002f\u003fpin=\u0040123",
                r"ssh:\u002f\u002f…\u0040…",
            ),
            // Surrounding non-address escapes stay intact
            (
                r"'s/a\/b/c/' for https:\u002f\u002fme:x\u0040a.test\u002fb",
                r"'s/a\/b/c/' for https:\u002f\u002f…\u0040a.test\u002fb",
            ),
            (
                r"https:\u002f\u002fme:x\u0040a.test\u002fb for 's/a\/b/c/'",
                r"https:\u002f\u002f…\u0040a.test\u002fb for 's/a\/b/c/'",
            ),
            // Benign escaped addresses with nothing to hide stay as written
            (
                r#"{"url":"https:\u002f\u002fexample.com/build"}"#,
                r#"{"url":"https:\u002f\u002fexample.com/build"}"#,
            ),
            (
                r#"{"url":"https\u003a\u002f\u002fexample.com\u002fbuild"}"#,
                r#"{"url":"https\u003a\u002f\u002fexample.com\u002fbuild"}"#,
            ),
            (
                r#"{"html":"\u003ca\u003ehttps:\u002f\u002fexample.com/build\u003c/a\u003e"}"#,
                r#"{"html":"\u003ca\u003ehttps:\u002f\u002fexample.com/build\u003c/a\u003e"}"#,
            ),
            (
                r"ssh:\u002f\u002fbox\u002fsrv\u002fa1b2c3d4e5f6a7b8c9d0\u002fapp",
                r"ssh:\u002f\u002fbox\u002fsrv\u002fa1b2c3d4e5f6a7b8c9d0\u002fapp",
            ),
            (
                r"C:\u002fUsers\u002fa1b2c3d4e5f6a7b8c9d0\u002fapp",
                r"C:\u002fUsers\u002fa1b2c3d4e5f6a7b8c9d0\u002fapp",
            ),
            (
                r"C\u003a\u002fUsers\u002fa1b2c3d4e5f6a7b8c9d0\u002fapp",
                r"C\u003a\u002fUsers\u002fa1b2c3d4e5f6a7b8c9d0\u002fapp",
            ),
            (
                r"GET https:\u002f\u002fregistry.example\u002fpkg returned 403 while installing \u0040team\/tool",
                r"GET https:\u002f\u002fregistry.example\u002fpkg returned 403 while installing \u0040team\/tool",
            ),
        ] {
            assert_eq!(without_secrets_in_output(said), shown, "in_output: {said}");
            assert_eq!(
                without_secrets_in_output_with_surviving(said).clean,
                shown,
                "with_surviving: {said}"
            );
            assert_eq!(without_secrets_in_output(shown), shown, "idempotent: {shown}");
            if said.starts_with('{') {
                assert!(
                    serde_json::from_str::<serde_json::Value>(shown).is_ok(),
                    "valid JSON stayed valid: {shown}"
                );
            }
        }

        // Many deferred query values must not exhaust repeat tracking for a
        // later ordinary password assignment.
        let mut trace = String::new();
        for i in 0..64 {
            trace.push_str(&format!("https://a.test/?access_token=query-{i:03}\n"));
        }
        trace.push_str("PASSWORD=orchid-7391\nretrying with orchid-7391");
        let cleaned = without_secrets_in_output(&trace);
        assert!(!cleaned.contains("orchid-7391"), "{cleaned}");
        assert!(cleaned.ends_with("PASSWORD=…\nretrying with …"), "{cleaned}");

        // Standalone paths (`without_secrets_in_path`)
        for (path, shown) in [
            (r"https:\/\/alice:s3cret\u0040example.test/app", r"https:\/\/…\u0040example.test/app"),
            (
                r"/srv/https:\u002f\u002falice:s3cret\u0040example.test\u002fapp",
                r"/srv/https:\u002f\u002f…\u0040example.test\u002fapp",
            ),
            (
                r"/srv/https\u003a\u002f\u002falice:s3cret\u0040example.test\u002fmy team\u002fapp\u003ftoken=t0k3n",
                r"/srv/https\u003a\u002f\u002f…\u0040example.test\u002fmy team\u002fapp\u003f…",
            ),
            (
                r"/srv/https:\u002fexample.test\u002fmy team\u002fapp\u0023secret=1",
                r"/srv/https:\u002fexample.test\u002fmy team\u002fapp\u0023…",
            ),
            (
                r"C:\u002fUsers\u002fa1b2c3d4e5f6a7b8c9d0\u002fapp",
                r"C:\u002fUsers\u002fa1b2c3d4e5f6a7b8c9d0\u002fapp",
            ),
        ] {
            assert_eq!(without_secrets_in_path(path), shown, "in_path: {path}");
            assert_eq!(without_secrets_in_path(shown), shown, "idempotent: {shown}");
            assert_eq!(without_secrets_in_plain_path(path), shown, "in_plain_path: {path}");
        }

        // Plain output and command redaction with JSON Unicode escapes
        assert_eq!(
            without_secrets_in_plain_output(
                "fatal: https:\x1b[31m\\u002f\\u002fbuild:s3cret\\u0040forge.test/config"
            ),
            r"fatal: https:\u002f\u002f…\u0040forge.test/config"
        );
        assert_eq!(
            without_secrets_in_command(
                "curl",
                &[r"https:\u002f\u002falice:s3cret\u0040example.test/app\u003ftoken=t0k3n"],
            ),
            r"curl https:\u002f\u002f…\u0040example.test/app\u003f…"
        );
        assert_eq!(
            without_secrets_in_command(
                "git",
                &[r"https\u003a\u002f\u002fa.test/?access_token=demo-pass", "demo-pass"],
            ),
            r"git https\u003a\u002f\u002fa.test/?… …"
        );
        assert_eq!(
            without_secrets_in_command(
                "git",
                &[r"https\u003a\u002f\u002fa.test/?access_token=p4ss", "p4ss"],
            ),
            r"git https\u003a\u002f\u002fa.test/?… …"
        );
        // Password ending in a scheme prefix is still tracked for repeat redaction
        assert_eq!(
            without_secrets_in_command("git", &["--token", "orchid!https://", "orchid!https://"]),
            "git --token … …"
        );
        // Decoded repeat matching a scheme-escaped address prefix must not
        // expose the address's query or slash-escaped sign-in
        assert_eq!(
            without_secrets_in_output(
                "PASSWORD=https:/abc\nh\\u0074tps:/abc.test/?customer=orchid"
            ),
            "PASSWORD=…\n….test/?…"
        );
        assert_eq!(
            without_secrets_in_output(
                "PASSWORD=https://account\nhttps:\\/\\/account confidential@example.test"
            ),
            "PASSWORD=…\nhttps://…@example.test"
        );
        // Many earlier URL query args must not exhaust command-wide repeat
        // tracking for a later ordinary password assignment
        let url_args: Vec<String> =
            (0..128).map(|i| format!("https://a.test/?access_token=query-{i:03}")).collect();
        let mut cmd_args: Vec<&str> = url_args.iter().map(String::as_str).collect();
        cmd_args.push("PASSWORD=p4ss");
        cmd_args.push("p4ss");
        let cmd_cleaned = without_secrets_in_command("git", &cmd_args);
        assert!(!cmd_cleaned.contains("p4ss"), "{cmd_cleaned}");
        assert!(cmd_cleaned.ends_with("PASSWORD=… …"), "{cmd_cleaned}");

        // `first_address_prefix_end`
        assert_eq!(
            first_address_prefix_end(r"/srv/https:\u002f\u002fexample.test"),
            Some(r"/srv/https:\u002f\u002f".len())
        );
        assert_eq!(
            first_address_prefix_end(r"/srv/https\u003A\u002F\u002Fexample.test"),
            Some(r"/srv/https\u003A\u002F\u002F".len())
        );
        assert_eq!(
            first_address_prefix_end(r"/srv/https\u003a\u002fexample.test"),
            Some(r"/srv/https\u003a\u002f".len())
        );
        assert_eq!(
            first_address_prefix_end(r"href=\u0022https\u003a\u002fexample.test"),
            Some(r"href=\u0022https\u003a\u002f".len())
        );
        assert_eq!(first_address_prefix_end(r"C:\u002fUsers\u002fme"), None);
        assert_eq!(first_address_prefix_end(r"C\u003a\u002fUsers\u002fme"), None);
    }

    #[test]
    fn plain_output_redaction_catches_escape_and_cr_split_secrets() {
        for (said, shown) in [
            (
                "fatal: https:\x1b[31m//build:s3cret@forge.test/config",
                "fatal: https://…@forge.test/config",
            ),
            (
                "fatal: https:\x1b[31m//build:s3\rcret@forge.test/config",
                "fatal: https://…@forge.test/config",
            ),
            (
                "fatal: https:\r//build:s3cret@forge.test/config",
                "fatal: https:\n//…@forge.test/config",
            ),
            (
                "fetching\rretrying https:\r//build:s3cret@forge.test/config",
                "fetching\nretrying https:\n//…@forge.test/config",
            ),
            ("https:\r\\/\\/u:p@forge.test/r", "https:\n//…@forge.test/r"),
            (
                "fatal: https:\x1b[31m\r//build:s3cret@forge.test/config",
                "fatal: https:\n//…@forge.test/config",
            ),
            (
                "fatal: https:\u{009b}31m//build:s3cret@forge.test/config",
                "fatal: https://…@forge.test/config",
            ),
            (
                "fatal: authentication failed: Bea\x1b[31mrer sample-value\r\n",
                "fatal: authentication failed: Bearer …\n",
            ),
            (
                "fatal: \x1b[31mhttps://build:s3cret@forge.test/repo\x1b[0m\rnext",
                "fatal: https://…@forge.test/repo\nnext",
            ),
            (
                r#"{"remote":"https\u003a//build:s3cret@forge.test/repo"}"#,
                r#"{"remote":"https\u003a//…@forge.test/repo"}"#,
            ),
            (
                r#"{"remote":"https:\u002f\u002fbuild:s3cret@forge.test/repo"}"#,
                r#"{"remote":"https:\u002f\u002f…@forge.test/repo"}"#,
            ),
            (
                r#"{"remote":"https://build:s3cret\u0040forge.test/repo"}"#,
                r#"{"remote":"https://…\u0040forge.test/repo"}"#,
            ),
            (
                r#""{\"remote\":\"https\\u003a//build:s3cret@forge.test/repo\"}""#,
                r#""{\"remote\":\"https\\u003a//…@forge.test/repo\"}""#,
            ),
            (
                r#"{"remote":"https\u003a//forge.test/repo","msg":"ok\n"}"#,
                r#"{"remote":"https\u003a//forge.test/repo","msg":"ok\n"}"#,
            ),
        ] {
            assert_eq!(without_secrets_in_plain_output(said), shown, "{said:?}");
            assert_eq!(without_secrets_in_plain_output(shown), shown, "idempotent: {shown:?}");
        }
        assert_eq!(
            without_secrets_in_command("git", &["custom-helper", "--token", "demo-token-12345"]),
            "git custom-helper --token …"
        );
        assert_eq!(
            without_secrets_in_command("git", &["--token", "p4ss", "p4ss", "bypass"]),
            "git --token … … bypass"
        );
        assert_eq!(
            without_secrets_in_command("git", &["PASSWORD=p4ss", "p4ss", "bypass"]),
            "git PASSWORD=… … bypass"
        );
        for (name, forbidden) in [
            ("https://build:privatepass\nPASSWORD=abc@forge.test", &["privatepass", "abc"][..]),
            (
                "Deploy https://forge.test/repo PASSWORD=ops@private-suffix",
                &["ops", "private-suffix"][..],
            ),
            ("draft plum-4827 https://forge.test/repo?x=1\nPASSWORD=plum-4827", &["plum-4827"][..]),
        ] {
            let cleaned = without_secrets_in_plain_path(name);
            for secret in forbidden {
                assert!(!cleaned.contains(secret), "leaked {secret:?} in {cleaned:?}");
            }
        }
        assert_eq!(without_secrets_in_plain_path("first\x1b]0;"), "first");
        assert_eq!(
            without_secrets_in_command(
                "git",
                &["custom-helper", "--token=demo-token-12345", "demo-token-12345"],
            ),
            "git custom-helper --token=… …"
        );
        assert_eq!(
            without_secrets_in_command(
                "git",
                &["commit", "-m", "Deploy https://forge.test/repo PASSWORD=ops@private-suffix"],
            ),
            "git commit -m Deploy https://forge.test/repo PASSWORD=…"
        );
        assert_eq!(
            without_secrets_in_command("jj", &["/tmp/https://forge.test/ws", "-r", "@-"],),
            "jj /tmp/https://forge.test/ws -r @-"
        );
        assert_eq!(
            without_secrets_in_command(
                "curl",
                &["-ualice:demo-pass", "https://forge.test/api", "alice:demo-pass"],
            ),
            "curl -u… https://forge.test/api …"
        );
        assert_eq!(
            without_secrets_in_command(
                "curl",
                &["-sualice:demo-pass", "https://forge.test/api", "alice:demo-pass"],
            ),
            "curl -su… https://forge.test/api …"
        );
        assert_eq!(
            without_secrets_in_command(
                "curl",
                &["-su", "alice:demo-pass", "https://forge.test/api"],
            ),
            "curl -su … https://forge.test/api"
        );
        assert_eq!(
            without_secrets_in_command("curl", &["-out.txt", "https://forge.test/api"]),
            "curl -out.txt https://forge.test/api"
        );
        assert_eq!(
            without_secrets_in_output("+ curl -u -v https://forge.test/api"),
            "+ curl -u -v https://forge.test/api"
        );
        assert_eq!(
            without_secrets_in_output("+ curl --url https://forge.test/api"),
            "+ curl --url https://forge.test/api"
        );
        assert_eq!(
            without_secrets_in_output("+ curl -out.txt https://forge.test/api"),
            "+ curl -out.txt https://forge.test/api"
        );
        assert_eq!(
            without_secrets_in_output("+ curl -duser=1 https://forge.test/api"),
            "+ curl -duser=1 https://forge.test/api"
        );
        assert_eq!(
            without_secrets_in_output(
                "+ curl --data '-upload report' -ualice:orchid-7391 https://forge.test"
            ),
            "+ curl --data '-upload report' -u… https://forge.test"
        );
        assert_eq!(
            without_secrets_in_output(
                "+ curl -sd '-upload report' -ualice:orchid-7391 https://forge.test"
            ),
            "+ curl -sd '-upload report' -u… https://forge.test"
        );
        // F7/F4/F6/F7(r1): Literal username starting with `<` or `[` is not a whole placeholder.
        assert_eq!(
            without_secrets_in_command("curl", &["-u<build>:demo-pass", "https://forge.test/api"],),
            "curl -u… https://forge.test/api"
        );
        assert_eq!(
            without_secrets_in_command(
                "curl",
                &["-u<build>:orchid-7391>", "https://forge.test/api"],
            ),
            "curl -u… https://forge.test/api"
        );
        assert_eq!(
            without_secrets_in_output("+ curl -u<build>:demo-pass https://forge.test"),
            "+ curl -u… https://forge.test"
        );
        assert_eq!(
            without_secrets_in_output("+ curl -u<build>:orchid-7391> https://forge.test"),
            "+ curl -u… https://forge.test"
        );
        assert_eq!(
            without_secrets_in_output("+ curl -u [ci]:orchid-7391 https://forge.test"),
            "+ curl -u … https://forge.test"
        );
        assert_eq!(
            without_secrets_in_command("curl", &["-u", "[ci]:orchid-7391", "https://forge.test"]),
            "curl -u … https://forge.test"
        );
        assert_eq!(
            without_secrets_in_command("curl", &["-u<USER:PASS>", "https://forge.test/api"]),
            "curl -u<USER:PASS> https://forge.test/api"
        );
        // F1(r1): JSON-escaped quotes and backslashes before `-u` do not abort the curl scan.
        assert_eq!(
            without_secrets_in_output(
                r#"+ curl -H \"Accept: json\" -u alice:demo-pass https://forge.test"#
            ),
            r#"+ curl -H \"Accept: json\" -u … https://forge.test"#
        );
        assert_eq!(
            without_secrets_in_output(r"+ curl -o C:\new\f -u alice:demo-pass https://forge.test"),
            r"+ curl -o C:\new\f -u … https://forge.test"
        );
        // F19/F5(r1): Wrapped curl invocations (env, assignments, sudo --user, timeout --signal).
        assert_eq!(
            without_secrets_in_output("+ env curl -ualice:demo-pass https://forge.test"),
            "+ env curl -u… https://forge.test"
        );
        assert_eq!(
            without_secrets_in_output(
                "+ /usr/bin/env -i FOO=bar curl -ualice:demo-pass https://forge.test"
            ),
            "+ /usr/bin/env -i FOO=bar curl -u… https://forge.test"
        );
        assert_eq!(
            without_secrets_in_output("+ timeout 30 curl -sualice:demo-pass https://forge.test"),
            "+ timeout 30 curl -su… https://forge.test"
        );
        assert_eq!(
            without_secrets_in_output(
                "+ sudo --user build curl -uci:orchid-7391 https://forge.test"
            ),
            "+ sudo --user build curl -u… https://forge.test"
        );
        assert_eq!(
            without_secrets_in_output(
                "+ timeout --signal TERM 30 curl -uci:orchid-7391 https://forge.test"
            ),
            "+ timeout --signal TERM 30 curl -u… https://forge.test"
        );
        // F2(r2): Flag-only `sudo --preserve-env` does not consume `echo` as a value.
        assert_eq!(
            without_secrets_in_output("+ sudo --preserve-env echo curl -u build-worker"),
            "+ sudo --preserve-env echo curl -u build-worker"
        );
        // F20/F13: Multiple curl -u credentials across --next.
        assert_eq!(
            without_secrets_in_output(
                "+ curl -ualice:first-pass https://one.test --next -ubob:second-pass https://two.test"
            ),
            "+ curl -u… https://one.test --next -u… https://two.test"
        );
        // F21/F14: Commas inside unquoted curl -u passwords stay part of the masked value.
        assert_eq!(
            without_secrets_in_output("+ curl -ualice:part,private https://forge.test"),
            "+ curl -u… https://forge.test"
        );
        assert_eq!(
            without_secrets_in_output("+ curl -ualice:,demo-pass-42 https://forge.test"),
            "+ curl -u… https://forge.test"
        );
        // F25: Dash-prefixed username in separate curl -u argument (while keeping `-v` / `-:` untouched).
        assert_eq!(
            without_secrets_in_command(
                "curl",
                &["-fsSu", "-build:orchid-7391", "https://example.test"],
            ),
            "curl -fsSu … https://example.test"
        );
        assert_eq!(
            without_secrets_in_output("+ curl -fsSu -build:orchid-7391 https://example.test"),
            "+ curl -fsSu … https://example.test"
        );
        assert_eq!(
            without_secrets_in_output("+ curl -u -: -ualice:demo-pass https://example.test"),
            "+ curl -u -: -u… https://example.test"
        );
        // F26: curl -u tracks the password portion alone for later bare repeats (same field & argv).
        assert_eq!(
            without_secrets_in_output(
                "+ curl '-ualice:orchid-7391' https://example.test\nretrying orchid-7391"
            ),
            "+ curl '-u…' https://example.test\nretrying …"
        );
        assert_eq!(
            without_secrets_in_command(
                "curl",
                &["-ualice:orchid-7391", "https://example.test", "orchid-7391"],
            ),
            "curl -u… https://example.test …"
        );
    }

    #[test]
    fn cross_field_redaction_preserves_ordinary_budget_and_handles_overlapping_secrets() {
        // F1: 70 deferred query tokens in field 0 must not displace a password in field 1.
        let mut prepare = String::new();
        for i in 0..70 {
            prepare.push_str(&format!("https://example.test/r{i}?access_token=qtok_{i:04}\n"));
        }
        prepare.push_str("retrying with orchid-7391");
        let mut launch = "PASSWORD=orchid-7391".to_owned();
        let mut fields = [&mut prepare, &mut launch];
        assert!(without_secrets_in_output_fields(&mut fields));
        assert!(!prepare.contains("orchid-7391"), "{prepare}");
        assert!(prepare.ends_with("retrying with …"), "{prepare}");
        assert_eq!(launch, "PASSWORD=…");

        // F5: Overlapping credentials across sibling fields must not leave a suffix visible.
        let mut error = "PASSWORD=shared123\nrejected shared123-private".to_owned();
        let mut warning = "PASSWORD=shared123-private".to_owned();
        let mut fields = [&mut error, &mut warning];
        assert!(without_secrets_in_output_fields(&mut fields));
        assert!(!error.contains("private") && !error.contains("shared123"), "{error}");
        assert_eq!(error, "PASSWORD=…\nrejected …");
        assert_eq!(warning, "PASSWORD=…");

        // F18/F10/F2/F3/F8: URL sign-in passwords (including ssh://, assignment-wrapped URLs,
        // and multi-level JSON-escaped URLs) are shared across sibling fields and same-field repeats.
        let mut url_warn = "fetch https://alice:demo-pass-42@forge.test/repo".to_owned();
        let mut url_err = "authentication rejected for demo-pass-42".to_owned();
        let mut fields = [&mut url_warn, &mut url_err];
        assert!(without_secrets_in_output_fields(&mut fields));
        assert_eq!(url_warn, "fetch https://…@forge.test/repo");
        assert_eq!(url_err, "authentication rejected for …");
        assert_eq!(
            without_secrets_in_output(
                "fetch https://alice:demo-pass-42@forge.test/repo\nrejected demo-pass-42"
            ),
            "fetch https://…@forge.test/repo\nrejected …"
        );
        assert_eq!(
            without_secrets_in_output("ssh://ci:orchid-7391@forge.test/repo\nretrying orchid-7391"),
            "ssh://…@forge.test/repo\nretrying …"
        );
        assert_eq!(
            without_secrets_in_output(
                "PASSWORD=https://ci:orchid-7391@forge.test\nretrying orchid-7391"
            ),
            "PASSWORD=…\nretrying …"
        );
        let mut nested_err = r"https\\u003a//alice:orchid-7391@forge.test".to_owned();
        let mut nested_warn = "retrying orchid-7391".to_owned();
        let mut fields = [&mut nested_err, &mut nested_warn];
        assert!(without_secrets_in_output_fields(&mut fields));
        assert!(!nested_err.contains("orchid-7391"), "{nested_err}");
        assert_eq!(nested_warn, "retrying …");

        // Line-wrapped URL sign-in passwords are collected before collapsing so
        // bare repeats in the same or sibling launch error are redacted too.
        let (clean_wrapped, wrapped_secrets) = without_secrets_in_output_collecting(
            "fetch https://build:sample-value-12345\n@forge.test/app.git",
        );
        assert_eq!(clean_wrapped, "fetch https://…@forge.test/app.git");
        assert_eq!(
            without_secrets_in_output_with_extra(
                "login failed: sample-value-12345",
                &wrapped_secrets,
            ),
            "login failed: …"
        );
        let (clean_trailing_ws, trailing_ws_secrets) = without_secrets_in_output_collecting(
            "fetch https://build:sample-value-12345 \n@forge.test/app.git",
        );
        assert_eq!(clean_trailing_ws, "fetch https://…@forge.test/app.git");
        assert_eq!(
            without_secrets_in_output_with_extra(
                "login failed: sample-value-12345",
                &trailing_ws_secrets,
            ),
            "login failed: …"
        );
        let (clean_single_host, single_host_secrets) = without_secrets_in_output_collecting(
            "fetch https://build:sample-\nvalue-12345@box/app.git",
        );
        assert_eq!(clean_single_host, "fetch https://…@box/app.git");
        assert_eq!(
            without_secrets_in_output_with_extra(
                "login failed: sample-value-12345",
                &single_host_secrets,
            ),
            "login failed: …"
        );
        assert_eq!(
            without_secrets_in_output("see http://intranet\nuser@box"),
            "see http://intranet\nuser@box"
        );
        let (clean_indented_mid, indented_mid_secrets) = without_secrets_in_output_collecting(
            "fetch https://build:sample-\n  value-\n  12345@forge.test/app.git",
        );
        assert_eq!(clean_indented_mid, "fetch https://…@forge.test/app.git");
        assert_eq!(
            without_secrets_in_output_with_extra(
                "login failed: sample-value-12345",
                &indented_mid_secrets,
            ),
            "login failed: …"
        );
        let (clean_split, split_secrets) = without_secrets_in_output_collecting(
            "fetch https://build:sample-part1\r\n  part2@forge.test/app.git",
        );
        assert_eq!(clean_split, "fetch https://…@forge.test/app.git");
        assert_eq!(
            without_secrets_in_output_with_extra("login failed: sample-part1part2", &split_secrets,),
            "login failed: …"
        );

        // More than 64 distinct credentials in a single trace are all retained
        // so the 65th+ credential is still redacted in a sibling launch error.
        let many_assignments: String =
            (1..=80).map(|i| format!("NPM_TOKEN=sample-value-{i:04}\n")).collect();
        let (clean_many, many_secrets) = without_secrets_in_output_collecting(&many_assignments);
        assert!(!clean_many.contains("sample-value-0065"), "{clean_many}");
        assert!(!clean_many.contains("sample-value-0080"), "{clean_many}");
        assert_eq!(
            without_secrets_in_output_with_extra(
                "login failed: sample-value-0065 and sample-value-0080",
                &many_secrets,
            ),
            "login failed: … and …"
        );

        // F26 cross-field: curl -u password portion is shared with sibling field.
        let mut curl_prep = "+ curl '-ualice:orchid-7391' https://example.test".to_owned();
        let mut curl_launch = "authentication rejected for orchid-7391".to_owned();
        let mut fields = [&mut curl_prep, &mut curl_launch];
        assert!(without_secrets_in_output_fields(&mut fields));
        assert_eq!(curl_prep, "+ curl '-u…' https://example.test");
        assert_eq!(curl_launch, "authentication rejected for …");

        // F28/F29/F32: argv command formatter shares URL passwords, handles `--user=...`,
        // and recognizes wrapped `curl` invocations without misreading wrapper flags.
        assert_eq!(
            without_secrets_in_command(
                "git",
                &["clone", "https://ci:orchid-7391@forge.test", "orchid-7391"],
            ),
            "git clone https://…@forge.test …"
        );
        assert_eq!(
            without_secrets_in_command(
                "curl",
                &["--user=alice:orchid-7391", "https://forge.test", "orchid-7391"],
            ),
            "curl --user=… https://forge.test …"
        );
        assert_eq!(
            without_secrets_in_command(
                "env",
                &["FOO=1", "curl", "-uci:orchid-7391", "https://forge.test"],
            ),
            "env FOO=1 curl -u… https://forge.test"
        );
        assert_eq!(
            without_secrets_in_command(
                "sudo",
                &["-u", "build", "curl", "-uci:orchid-7391", "https://forge.test"],
            ),
            "sudo -u build curl -u… https://forge.test"
        );
        // F1/F3(r1): Per-wrapper option tables do not let `sudo -n`/`-s`/`-k` or `time -p` swallow `curl`.
        assert_eq!(
            without_secrets_in_command(
                "sudo",
                &["-n", "curl", "-uci:orchid-7391", "https://forge.test"],
            ),
            "sudo -n curl -u… https://forge.test"
        );
        assert_eq!(
            without_secrets_in_command(
                "time",
                &["-p", "curl", "-u", "ci:orchid-7391", "https://forge.test"],
            ),
            "time -p curl -u … https://forge.test"
        );
        // F1/F2/F3/F4(r2): `env -S`, `xargs --max-chars`/`-J`, and `timeout -p 1e1` reach curl.
        assert_eq!(
            without_secrets_in_command(
                "env",
                &["-S", "curl", "-u", "ci:orchid-7391", "https://forge.test"],
            ),
            "env -S curl -u … https://forge.test"
        );
        assert_eq!(
            without_secrets_in_command(
                "xargs",
                &["--max-chars", "4096", "curl", "-u", "ci:orchid-7391", "https://forge.test"],
            ),
            "xargs --max-chars 4096 curl -u … https://forge.test"
        );
        assert_eq!(
            without_secrets_in_command(
                "xargs",
                &["-J", "{}", "curl", "-u", "ci:orchid-7391", "{}"],
            ),
            "xargs -J {} curl -u … {}"
        );
        assert_eq!(
            without_secrets_in_command(
                "timeout",
                &["-p", "1e1", "curl", "-u", "ci:orchid-7391", "https://forge.test"],
            ),
            "timeout -p 1e1 curl -u … https://forge.test"
        );
        // F2/F4(r1): Multi-byte UTF-8 curl arguments never panic the `--user=` prefix check.
        assert_eq!(
            without_secrets_in_command(
                "curl",
                &["--data", "café☕", "résumé.txt", "--user=alice:orchid-7391"],
            ),
            "curl --data café☕ résumé.txt --user=…"
        );

        // F30/Ask F9/F31/Ask F5/Ask F8: mixed quoting, shell line continuations,
        // closing tags/redirects, and shell-escaped password repeat tracking.
        assert_eq!(
            without_secrets_in_output(
                "+ curl -u alice:'orchid 7391' https://forge.test\nrejected orchid 7391"
            ),
            "+ curl -u … https://forge.test\nrejected …"
        );
        assert_eq!(
            without_secrets_in_output(
                "+ curl -uci:\"orchid private\" https://forge.test\nrejected orchid private"
            ),
            "+ curl -u… https://forge.test\nrejected …"
        );
        assert_eq!(
            without_secrets_in_output(
                "+ curl -uci:orchid\\ private https://forge.test\nrejected orchid private"
            ),
            "+ curl -u… https://forge.test\nrejected …"
        );
        assert_eq!(
            without_secrets_in_output("curl -u \\\n alice:orchid-7391 https://forge.test"),
            "curl -u \\\n … https://forge.test"
        );
        // F17: Mid-word POSIX line continuation inside a curl credential word.
        assert_eq!(
            without_secrets_in_output(
                "curl -u ci:\\\norchid-7391 https://forge.test\nrejected orchid-7391"
            ),
            "curl -u … https://forge.test\nrejected …"
        );
        // Ask F9: Attached `-u[build:pass]` and `--user=[build:pass]` stay redacted.
        assert_eq!(
            without_secrets_in_command("curl", &["-u[build:orchid-7391]", "https://forge.test"]),
            "curl -u… https://forge.test"
        );
        assert_eq!(
            without_secrets_in_command(
                "curl",
                &["--user=[build:orchid-7391]", "https://forge.test"],
            ),
            "curl --user=… https://forge.test"
        );
        assert_eq!(
            without_secrets_in_output(
                "<bash-input>curl -u ci:orchid-7391</bash-input>\nauth failed for orchid-7391"
            ),
            "<bash-input>curl -u …</bash-input>\nauth failed for …"
        );
        assert_eq!(
            without_secrets_in_output(
                "+ curl -u ci:orchid-7391>/tmp/out\nauth failed for orchid-7391"
            ),
            "+ curl -u …>/tmp/out\nauth failed for …"
        );

        // F3/F6: Secrets collected during prepare-script redaction clean a later bare launch error,
        // and Debug formatting CollectedSecrets never prints the plaintext values.
        let (clean_prepare, prepare_secrets) = without_secrets_in_output_collecting(
            "Prepare script failed (exit 1):\nPASSWORD=demo-pass-42",
        );
        assert_eq!(clean_prepare, "Prepare script failed (exit 1):\nPASSWORD=…");
        let debug_repr = format!("{prepare_secrets:?}");
        assert!(!debug_repr.contains("demo-pass-42"), "{debug_repr}");
        assert_eq!(
            without_secrets_in_output_with_extra(
                "authentication rejected for demo-pass-42",
                &prepare_secrets
            ),
            "authentication rejected for …"
        );
    }

    #[test]
    fn non_address_redaction_stays_linear_on_adversarial_input() {
        let start = std::time::Instant::now();
        for text in [
            format!("Bearer {}", "\\".repeat(200_000)),
            "aaaaaaaaaaaaaa1bearer\n".repeat(10_000),
            format!("NPM_TOKEN={}", "a".repeat(200_000)),
            ":\\".repeat(100_000),
            r"\u002f".repeat(50_000),
            format!("https://a.test{}", ",".repeat(65_536)),
        ] {
            let _ = without_secrets_in_output(&text);
        }
        for text in [
            format!("{}{}", "https://a.test/x ".repeat(10_000), " @team/tool".repeat(5_000)),
            format!("https://a.test/x returned {}", "@".repeat(50_000)),
        ] {
            let _ = unescape_addresses(&text, true);
        }
        let deep_url = format!("https://site.test{}", "/a".repeat(2_000));
        assert_eq!(page_without_secrets(&deep_url), deep_url);
        assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
    }

    #[test]
    fn multiline_sign_ins_broken_before_host_are_redacted() {
        let cases = [
            (
                "clone failed: https://build:orchid-417\n@forge.test/app.git",
                "clone failed: https://…@forge.test/app.git",
            ),
            (
                "clone failed: https://build:orchid-417\r\n@forge.test/app.git",
                "clone failed: https://…@forge.test/app.git",
            ),
            (
                "clone failed: https://build:orchid-417\n@forge.test/app.git?token=q-secret#frag",
                "clone failed: https://…@forge.test/app.git?…",
            ),
            (
                "clone failed: https://build:line1\nline2@forge.test/app.git",
                "clone failed: https://…@forge.test/app.git",
            ),
            (
                "clone failed: https://build:line1\nline2\n@forge.test/app.git",
                "clone failed: https://…@forge.test/app.git",
            ),
            (
                "clone failed: https://build:alpha\nbravo\ncharlie\ndelta\necho\n@forge.test/app.git",
                "clone failed: https://…@forge.test/app.git",
            ),
            (
                "clone failed: https://build:orchid-417\n@box/app.git",
                "clone failed: https://…@box/app.git",
            ),
            (
                "clone failed: https://my.user\n@forge.test/app.git",
                "clone failed: https://…@forge.test/app.git",
            ),
            (
                "clone failed: https://build:orchid-417\n  @forge.test/app.git",
                "clone failed: https://…@forge.test/app.git",
            ),
            (
                "clone failed: https://build:orchid-417\n@forge.test/repo?contact=ops@private.example",
                "clone failed: https://…@…",
            ),
            (
                "https://one:first\n@a.test failed over to https://two:second\n@b.test",
                "https://…@b.test",
            ),
            (
                "clone failed: https://build:pa/ss\n@forge.test/app.git",
                "clone failed: https://…@forge.test/app.git",
            ),
            (
                "clone failed: https://build:pa?ss\n@forge.test/app.git",
                "clone failed: https://…@forge.test/app.git",
            ),
            (
                "clone failed: https://build:pa#ss\n@forge.test/app.git",
                "clone failed: https://…@forge.test/app.git",
            ),
            (
                "clone failed: https://build:line1\nli/ne2@forge.test/app.git",
                "clone failed: https://…@forge.test/app.git",
            ),
            (
                "clone failed: https://build:line1\nx@y.z@forge.test/repo?contact=ops@private.example",
                "clone failed: https://…@…",
            ),
            (
                "clone failed: https:\\/\\/build:orchid-417\n@forge.test/app.git",
                "clone failed: https:\\/\\/…@forge.test/app.git",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(without_secrets_in_output(input), expected, "in_output: {input:?}");
            assert_eq!(without_secrets_in_plain_output(input), expected, "plain: {input:?}");
            assert!(!without_secrets_in_output(input).contains("orchid-417"), "{input:?}");
            assert!(!without_secrets_in_output(input).contains("line1"), "{input:?}");
            assert!(!without_secrets_in_output(input).contains("pa/ss"), "{input:?}");
            assert!(!without_secrets_in_output(input).contains("li/ne2"), "{input:?}");
            assert!(!without_secrets_in_output(input).contains("private.example"), "{input:?}");
            assert!(!without_secrets_in_output(input).contains("second"), "{input:?}");
        }

        // Unrelated multi-line URLs followed by emails or scoped packages stay untouched.
        for safe in [
            "see https://example.com/docs\ncontact support@example.com",
            "see https://example.com\n@team/tool",
            "see http://intranet/docs\n@team/tool failed",
            "see http://intranet:8080/docs\n@team/tool failed",
            "see https://example.com/docs\nsupport@example.com",
            "see https://example.com\nsupport@example.com",
        ] {
            assert_eq!(without_secrets_in_output(safe), safe, "preserved: {safe:?}");
        }
    }

    #[test]
    fn known_configured_secrets_are_redacted_even_when_quoted_alone() {
        let secrets =
            vec!["orchid-417".to_owned(), "p4ss".to_owned(), "1".to_owned(), "true".to_owned()];
        assert_eq!(
            without_secrets_in_output_with_known("invalid credential 'orchid-417'", &secrets),
            "invalid credential '…'"
        );
        assert_eq!(
            without_secrets_in_output_with_known(
                r#"invalid credential "orchid\u002d417""#,
                &secrets
            ),
            r#"invalid credential "…""#
        );
        assert_eq!(
            without_secrets_in_output_with_known("bad token 'p4ss' (code 1, true)", &secrets),
            "bad token '…' (code 1, true)"
        );
        // Short (< 8 chars) secrets respect word boundaries so ordinary words stay intact.
        assert_eq!(
            without_secrets_in_output_with_known("bypassed p4ssword check", &secrets),
            "bypassed p4ssword check"
        );
        // Plain launch-error fast path also collects wrapped URL sign-in passwords
        // so bare repeats in the same message are redacted even without known secrets.
        assert_eq!(
            without_secrets_in_plain_output_with_known(
                "fetch https://build:sample-value-12345\n@forge.test/app.git\nrejected sample-value-12345",
                &[],
            ),
            "fetch https://…@forge.test/app.git\nrejected …"
        );
    }

    #[test]
    fn follow_up_redaction_edge_cases_in_paths_yaml_and_search_queries() {
        // Base64 Basic credential spanning `/` in a plain path.
        assert_eq!(
            without_secrets_in_plain_path("/srv/Authorization: Basic dXNlcjp/wYXNz"),
            "/srv/Authorization: Basic …"
        );
        // Bare repeat across path components shares secrets from component headers.
        assert_eq!(
            without_secrets_in_plain_path("/srv/X-Api-Key: orchid-pass/orchid-pass"),
            "/srv/X-Api-Key: …"
        );
        assert_eq!(
            without_secrets_in_plain_path("/srv/X-Api-Key: \"orchid-pass\"/orchid-pass"),
            "/srv/X-Api-Key: \"…\"/…"
        );
        assert_eq!(
            without_secrets_in_plain_path("/srv/orchid-pass/X-Api-Key: orchid-pass"),
            "/srv/…/X-Api-Key: …"
        );
        // Path-embedded header inside error prose.
        assert_eq!(
            without_secrets_in_output_with_path_headers(
                "docs/Authorization: Basic dXNlcjpwYXNz is too large to diff."
            ),
            "docs/Authorization: Basic …"
        );
        assert_eq!(
            without_secrets_in_output_with_path_headers(
                "error: docs/Authorization: Basic dXNlcjp/wYXNz: patch does not apply"
            ),
            "error: docs/Authorization: Basic …"
        );
        // Multi-word percent-encoded quoted secret in a search query.
        let empty = CollectedSecrets::default();
        assert_eq!(
            without_secrets_in_search_query("apikey%3D%22%62lue orchid\"", &empty),
            "apikey=\"…\""
        );
        // Combining a short token-level secret and a multi-word quoted secret never restores either.
        let combined_search = without_secrets_in_search_query(
            "why password%3A%20xy apikey%3D%22%62lue orchid%22",
            &empty,
        );
        assert!(
            !combined_search.contains("xy")
                && !combined_search.contains("blue")
                && !combined_search.contains("orchid"),
            "{combined_search}"
        );
        // Unrelated percent-encoding stays intact when per-token redaction already hides everything.
        assert_eq!(
            without_secrets_in_search_query("a%2Fb apikey%3Dorchid-pass", &empty),
            "a%2Fb apikey=…"
        );
        // YAML single-quoted value with internal `":` and trailing `#` comment or trailing text.
        assert_eq!(
            without_secrets_in_output("api_key: 'ab\":cdef' # rotated"),
            "api_key: '…' # rotated"
        );
        assert_eq!(without_secrets_in_output("api_key: 'ab\":cdef' part2"), "api_key: …");
        assert_eq!(without_secrets_in_output("X-Api-Key: 'part1' part2"), "X-Api-Key: …");
        // YAML doubled-apostrophe value shares its unescaped spelling with bare copies.
        let mut shared = CollectedSecrets::default();
        collect_search_query_secrets("X-Api-Key: 'team''privatepart'", &mut shared);
        assert_eq!(
            without_secrets_in_search_query("why was team'privatepart rejected", &shared),
            "why was … rejected"
        );
        assert_eq!(
            without_secrets_in_output(
                "X-Api-Key: 'team''privatepart'\nwhy was team'privatepart rejected"
            ),
            "X-Api-Key: '…'\nwhy was … rejected"
        );
        // Plain path with `Authorization=` assignment after `/`, including base64 `/` span.
        assert_eq!(
            without_secrets_in_plain_path("/srv/Authorization=Basic dXNlcjpwYXNz"),
            "/srv/Authorization=Basic …"
        );
        assert_eq!(
            without_secrets_in_plain_path("/srv/Authorization=Basic dXNlcjp/wYXNz"),
            "/srv/Authorization=Basic …"
        );
        // Quoted YAML key with doubled apostrophes and multiline quoted YAML scalars.
        assert_eq!(
            without_secrets_in_output(
                "'X-Api-Key': 'team''privatepart'\nwhy was team'privatepart rejected"
            ),
            "'X-Api-Key': '…'\nwhy was … rejected"
        );
        assert_eq!(
            without_secrets_in_output("X-Api-Key: 'team''east\n  privatepart'"),
            "X-Api-Key: '…'"
        );
        assert_eq!(
            without_secrets_in_output("'X-Api-Key': 'orchid\n  privatepart'"),
            "'X-Api-Key': '…'"
        );
        // Unclosed quote before an unindented next key does not swallow the next line.
        assert_eq!(
            without_secrets_in_output("X-Api-Key: 'unclosed\nother_key: visible"),
            "X-Api-Key: …\nother_key: visible"
        );
        // YAML double-quoted hex escapes share their decoded spelling with bare repeats.
        assert_eq!(
            without_secrets_in_output(
                "rejected blueAorchid\npassword: \"blue\\x41orchid\" # rotated"
            ),
            "rejected …\npassword: \"…\" # rotated"
        );
        // Column-zero uppercase folded `AUTHORIZATION=Basic` assignment.
        assert_eq!(
            without_secrets_in_output("AUTHORIZATION=Basic\n  dXNlcjpwYXNz"),
            "AUTHORIZATION=Basic\n  …"
        );
        assert_eq!(
            without_secrets_in_output("AUTHORIZATION=Basic \n  dXNlcjpwYXNz"),
            "AUTHORIZATION=Basic \n  …"
        );
        assert_eq!(
            without_secrets_in_output("AUTHORIZATION=Basic\n  HOME=/Users/me"),
            "AUTHORIZATION=Basic\n  HOME=/Users/me"
        );
        assert_eq!(
            without_secrets_in_output("AUTHORIZATION=Basic\nHOME=/Users/me"),
            "AUTHORIZATION=Basic\nHOME=/Users/me"
        );
        // Multiline YAML quoted Authorization and Cookie headers (unquoted keys) and long scalars.
        assert_eq!(
            without_secrets_in_output("headers:\n  Authorization: \"Bearer abc\n    defprivate\""),
            "headers:\n  Authorization: \"Bearer …\""
        );
        assert_eq!(
            without_secrets_in_output("headers:\n  Cookie: \"sid=abc\n    defprivate\""),
            "headers:\n  Cookie: \"…\""
        );
        let long_yaml =
            format!("X-Api-Key: 'first\n{}  lastsecret'", "  middleline0123456789\n".repeat(40));
        assert_eq!(without_secrets_in_output(&long_yaml), "X-Api-Key: '…'");
        // Multiline YAML scalar registers its folded spelling for bare repeats.
        assert_eq!(
            without_secrets_in_output(
                "'X-Api-Key': 'orchid7\n  privatepart'\nrejected orchid7 privatepart"
            ),
            "'X-Api-Key': '…'\nrejected …"
        );
        // Quoted Authorization with hex escape registers decoded credential.
        assert_eq!(
            without_secrets_in_output(
                "'Authorization': \"Basic abcd\\x41orchid\"\nrejected abcdAorchid"
            ),
            "'Authorization': \"Basic …\"\nrejected …"
        );
        // Slash-separated Basic credentials starting with `/` or followed by diagnostic prose.
        assert_eq!(
            without_secrets_in_output_with_path_headers(
                "/srv/Authorization=Basic dXNlcjp/wYXNz permission denied"
            ),
            "/srv/Authorization=Basic … permission denied"
        );
        assert_eq!(
            without_secrets_in_output_with_path_headers("/srv/Authorization=Basic /2FiY2Q="),
            "/srv/Authorization=Basic …"
        );
        // Command redaction shares credentials extracted from slash-prefixed path args.
        assert_eq!(
            without_secrets_in_command(
                "git",
                &["diff", "--", "/srv/Authorization=Basic abcd1234xyz", "abcd1234xyz"],
            ),
            "git diff -- /srv/Authorization=Basic … …"
        );
        assert_eq!(
            without_secrets_in_command(
                "git",
                &["diff", "--", "/srv/X-Api-Key: orchid-pass", "orchid-pass"],
            ),
            "git diff -- /srv/X-Api-Key: … …"
        );
        // Non-ASCII stderr and paths never panic in slash-header scanning.
        for non_ascii in [
            "fatal: Kein Git-Repository (bis zum Einhängepunkt /)",
            "mkdir: impossible de créer le répertoire « /srv/x »",
            "mkdir: /srv/café=/child: Permission denied",
            "/Users/josé:/tmp",
        ] {
            assert_eq!(without_secrets_in_output_with_path_headers(non_ascii), non_ascii);
        }
        // Multiple slash-separated Authorization assignments on one line both redact.
        assert_eq!(
            without_secrets_in_output_with_path_headers(
                "/srv/Authorization=Basic abc/def/Authorization=Basic orchid-pass"
            ),
            "/srv/Authorization=Basic …/Authorization=Basic …"
        );
        // Nested secrets inside multiline/quoted YAML scalars still register for bare repeats.
        assert_eq!(
            without_secrets_in_output(
                "X-Api-Key: 'outer\n  X-Api-Key: orchid-inner\n  end'\nrejected orchid-inner"
            ),
            "X-Api-Key: '…'\nrejected …"
        );
        assert_eq!(
            without_secrets_in_output(
                "'password': '{\"password\":\"orchid-7391\"}'\nrejected orchid-7391"
            ),
            "'password': '…'\nrejected …"
        );
        // Escaped trailing backslash in double-quoted YAML folds newline to a space.
        assert_eq!(
            without_secrets_in_output("password: \"alpha\\\\\n  beta\"\nrejected alpha\\ beta"),
            "password: \"…\"\nrejected …"
        );
        // Folded VAPID authorization parameters stay redacted.
        assert_eq!(
            without_secrets_in_output("AUTHORIZATION=vapid\n  t=signed-token-123, k=pub-key-456"),
            "AUTHORIZATION=vapid\n  …"
        );
        // Quoted Authorization passphrase is redacted rather than treated as unquoted prose.
        assert_eq!(
            without_secrets_in_output("Authorization: \"orchid garden lantern\""),
            "Authorization: \"…\""
        );
        // Double-percent-encoded search query and literal-term preservation.
        assert_eq!(
            without_secrets_in_search_query("a%2Fb apikey%253Dorchid-pass", &empty),
            "a%2Fb apikey=…"
        );
        let preserved_search =
            without_secrets_in_search_query("a%2Fb apikey%3D%22%62lue orchid%22", &empty);
        assert!(
            preserved_search.starts_with("a%2Fb ")
                && !preserved_search.contains("blue")
                && !preserved_search.contains("orchid"),
            "{preserved_search}"
        );
    }
}
