//! Repositories and worktrees on another machine.
//!
//! A repository on a host is a clone there, with that machine's own git
//! and its own access to the remote: nothing of a repository is sent from
//! this Mac. Its worktrees are made and removed by the machine's git, in
//! the same layout Tempest uses here (`~/tempest/worktrees/<repo>/<name>`),
//! so that work started there is like work started here.
//!
//! Everything goes through [`HostRunner`], which runs one program on the
//! machine. The app's runner speaks to herdr-core; the tests' runs the
//! program on this machine, against real repositories in a scratch home.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv6Addr;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::hosts::{
    HostFolder, HostFolders, HostListing, HostRepo, LinkedFolder, ListedHostWorktree, MovedMain,
    fits_host_path, is_drive_path, is_full_path_there, join_remote_path, whole_drive,
};
use crate::issue::one_line;
use crate::redact::names_without_secrets;
#[cfg(test)]
use crate::redact::without_sign_ins;
pub use crate::redact::{
    CollectedSecrets, first_address_prefix_end, without_secrets, without_secrets_in_output,
    without_secrets_in_output_collecting, without_secrets_in_path,
    without_secrets_in_plain_output_with_known,
};
use crate::redact::{
    has_only_a_path, is_over_ssh, is_single_slash_scheme, looks_like_token, mixed_runs,
    percent_decode, percent_decode_bytes, without_secrets_in_output_with_extra,
    without_secrets_in_output_with_surviving, without_secrets_in_plain_output,
    without_secrets_in_plain_output_with_known_and_ranges, without_secrets_in_plain_path,
};
use crate::types::VcsType;
pub use crate::vcs::BranchAt;
use crate::vcs::{BRANCH_MOVED_ERROR, GITLINK_HISTORY, Head, LogText, SubmoduleWork};
use crate::worktree::{is_valid_worktree_name, printed_remote_url, repo_slug};

/// What a program run on a machine left.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunOutput {
    /// Its exit code; none when a signal ended it or it ran out of time.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    /// True when the transport truncated stdout/stderr (never treat as authoritative).
    pub truncated: bool,
    /// True when stdout contained invalid UTF-8 bytes that had to be replaced.
    pub stdout_lossy: bool,
}

impl RunOutput {
    pub fn succeeded(&self) -> bool {
        self.code == Some(0)
    }

    /// True when output was neither truncated by the transport nor corrupted by invalid UTF-8.
    pub fn is_complete_utf8(&self) -> bool {
        !self.truncated && !self.stdout_lossy
    }

    /// Whether `part` of what it printed may not be what was there: U+FFFD stands
    /// for bytes that are not UTF-8, but a file's name can have that character too.
    /// Where nothing had to be replaced, it is the file's own.
    fn may_be_replaced(&self, part: &str) -> bool {
        self.stdout_lossy && part.contains('\u{FFFD}')
    }

    /// Verify output is complete valid UTF-8, returning an error suitable for refusing
    /// partial or undecodable identity-bearing host responses.
    pub fn require_complete_utf8(&self, command: &str) -> Result<(), String> {
        if self.truncated {
            return Err(format!("output from '{command}' on the host was truncated"));
        }
        if self.stdout_lossy {
            return Err(format!("output from '{command}' on the host was not valid UTF-8"));
        }
        Ok(())
    }

    /// What it said went wrong, or failing that what it printed, to be shown:
    /// git can name an address from the machine's own settings, whose sign-in,
    /// query and what in its path looks like a token are left out
    /// ([`without_secrets_in_plain_output`], covering JSON-escaped and
    /// escape-split addresses as well as non-address secrets). Nothing is
    /// repeated of what was cut off, as half an address does not show where
    /// its sign-in is.
    pub fn reason(&self) -> String {
        if self.truncated {
            return "what it said was cut off".to_owned();
        }
        let said = if self.stderr.trim().is_empty() { &self.stdout } else { &self.stderr };
        if said.trim().is_empty() {
            return String::new();
        }
        without_secrets_in_plain_output(said.trim_matches(['\n', '\r'])).trim().to_owned()
    }

    /// [`RunOutput::reason`], with more left out of it by `hide`. That is given
    /// the [`without_secrets_in_output`] text and the raw (plus optional
    /// slash-unescaped) texts with their surviving-byte masks (spaces around
    /// the text are kept: they can be a part of a secret).
    fn reason_without(&self, hide: impl FnOnce(&str, &[(&str, &[bool])]) -> String) -> String {
        if self.truncated {
            return "what it said was cut off".to_owned();
        }
        let said = if self.stderr.trim().is_empty() { &self.stdout } else { &self.stderr };
        if said.trim().is_empty() {
            return String::new();
        }
        let raw = said.trim_matches(['\n', '\r']);
        let redacted = without_secrets_in_output_with_surviving(raw);
        let mut bases: Vec<(&str, &[bool])> = vec![(raw, &redacted.raw_surviving)];
        if let Some((ref unesc, ref surv)) = redacted.unescaped {
            bases.push((unesc.as_str(), surv.as_slice()));
        }
        hide(&redacted.clean, &bases).trim().to_owned()
    }
}

/// Runs a program on a machine, with no shell between: arguments arrive
/// as they are given. `Err` is for not having been able to run it at all
/// (the machine is out of reach); a program that fails is an `Ok`.
pub trait HostRunner {
    fn run(&self, argv: &[&str], cwd: Option<&str>, within: Duration) -> Result<RunOutput, String>;

    /// Like [`Self::run`], returning any secret values extracted while
    /// redacting a transport error alongside the redacted error string.
    ///
    /// Runners that redact errors in [`Self::run`] should override this to
    /// redact with [`without_secrets_in_output_collecting`] so callers that
    /// collect secrets (such as [`run_prepare_script_collecting`]) do not lose
    /// them to an earlier non-collecting redaction pass.
    fn run_collecting(
        &self,
        argv: &[&str],
        cwd: Option<&str>,
        within: Duration,
    ) -> Result<RunOutput, (String, CollectedSecrets)> {
        self.run(argv, cwd, within).map_err(|error| without_secrets_in_output_collecting(&error))
    }

    /// Like [`Self::run`], streaming raw bytes on stdin (so sensitive data never enters `argv`).
    fn run_with_stdin(
        &self,
        argv: &[&str],
        cwd: Option<&str>,
        stdin: &[u8],
        within: Duration,
    ) -> Result<RunOutput, String> {
        let _ = (argv, cwd, stdin, within);
        Err("Host runner does not support stdin streaming.".to_owned())
    }
}

/// For what answers at once.
pub const QUICK: Duration = Duration::from_secs(20);
/// For whose worktrees the listed ones are, which each listing waits for.
const WHOSE: Duration = Duration::from_secs(5);
/// For git on a working copy: a checkout of a large repository.
pub const SLOW: Duration = Duration::from_secs(180);
/// For what talks to the remote: a fetch, a clone. The longest
/// herdr-core lets a program without a terminal run.
pub const NETWORK: Duration = Duration::from_secs(600);

fn git(
    runner: &dyn HostRunner,
    cwd: &str,
    args: &[&str],
    within: Duration,
) -> Result<RunOutput, String> {
    let mut argv = vec!["git"];
    argv.extend_from_slice(args);
    runner.run(&argv, Some(cwd), within)
}

/// Run git and hold it to succeeding.
fn git_ok(
    runner: &dyn HostRunner,
    cwd: &str,
    args: &[&str],
    within: Duration,
) -> Result<String, String> {
    let out = git(runner, cwd, args, within)?;
    printed_by(args.first().copied().unwrap_or_default(), out)
}

/// What `git <sub>` printed, held to having succeeded.
fn printed_by(sub: &str, out: RunOutput) -> Result<String, String> {
    if out.succeeded() {
        out.require_complete_utf8(&format!("git {sub}"))?;
        return Ok(out.stdout);
    }
    let reason = out.reason();
    Err(match (out.code, reason.is_empty()) {
        (None, _) => format!("git {sub} took too long"),
        (_, true) => format!("git {sub} failed"),
        (_, false) => reason,
    })
}

/// A remote's address without the sign-in it may carry, which is this
/// machine's: another one clones with its own access. The user name of an
/// `ssh://` address stays, being part of where it leads; over https a token
/// can stand in its place.
pub fn without_sign_in(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let Some((sign_in, host)) = authority.rsplit_once('@') else {
        return url.to_owned();
    };
    match sign_in.split(':').next().filter(|user| is_over_ssh(scheme) && !user.is_empty()) {
        Some(user) => format!("{scheme}://{user}@{host}{path}"),
        None => format!("{scheme}://{host}{path}"),
    }
}

/// The parts of an address's path that look like a token: 16 characters or
/// more, with letters and digits mixed. This is a guess, as nothing tells a
/// token from a name. The last part is the repository's name whatever it looks
/// like, and over ssh it is a key that gives access.
fn token_parts(url: &str) -> Vec<&str> {
    path_token_parts(url, false)
}

/// [`token_parts`], with the last part too when `last` is true: for an
/// address a machine went to, whose last part can be a token as well.
fn path_token_parts(url: &str, last: bool) -> Vec<&str> {
    let Some((_, rest)) = url.split_once("://").filter(|(scheme, _)| !is_over_ssh(scheme)) else {
        return Vec::new();
    };
    let mut parts: Vec<&str> = rest.trim_end_matches('/').split('/').skip(1).collect();
    if !last {
        parts.pop();
    }
    parts.retain(|part| looks_like_token(part));
    parts
}

/// What git on a machine was told to talk to. Git takes either in the same
/// place, and a remote it does not know for an address.
#[derive(Clone, Copy)]
pub(crate) enum Source<'a> {
    /// A remote of the repository, by its name.
    Remote(&'a str),
    Address(&'a str),
}

/// Shown instead of a fetch error when a fallback address lookup cannot tell
/// where git went (or a secret-bearing part of the address was lossy), so an
/// ordinary password repeated by the server cannot leak.
const UNCHECKED_HOST_ADDRESS: &str = "the host could not say which address git went to";

/// What a single git address lookup answered.
enum AddressLookup {
    /// Succeeded with a usable single-line UTF-8 address.
    Found(String),
    /// Succeeded with a single-line non-truncated address containing invalid
    /// UTF-8 bytes replaced with U+FFFD.
    Lossy(String),
    /// Ran and exited non-zero (for example, no remote of that name).
    Failed,
    /// Could not be run, was stopped, was truncated, or returned empty/multiline output.
    Unavailable,
}

fn address_lookup(runner: &dyn HostRunner, cwd: &str, source: Source) -> AddressLookup {
    let ask = match source {
        Source::Remote(name) | Source::Address(name) if name.starts_with('-') => {
            return AddressLookup::Unavailable;
        }
        Source::Remote(name) => ["git", "remote", "get-url", name],
        Source::Address(address) => ["git", "ls-remote", "--get-url", address],
    };
    let Ok(out) = runner.run(&ask, Some(cwd), QUICK) else {
        return AddressLookup::Unavailable;
    };
    if !out.succeeded() {
        return match out.code {
            Some(_) => AddressLookup::Failed,
            None => AddressLookup::Unavailable,
        };
    }
    if out.truncated {
        return AddressLookup::Unavailable;
    }
    let url = out.stdout.strip_suffix('\n').unwrap_or(&out.stdout);
    if url.is_empty() || url.contains('\n') {
        return AddressLookup::Unavailable;
    }
    match out.stdout_lossy {
        false => AddressLookup::Found(url.to_owned()),
        true => AddressLookup::Lossy(url.to_owned()),
    }
}

/// Whether a lossy URL had a U+FFFD replacement inside a part that can carry
/// non-token secrets (scheme, authority, or query/fragment), meaning those
/// secret bytes can no longer be matched reliably.
fn lossy_url_has_corrupted_secret(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    if scheme.contains('\u{FFFD}') {
        return true;
    }
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.contains('\u{FFFD}') {
        return true;
    }
    if let Some(at) = rest.find(['?', '#']).filter(|_| !has_only_a_path(scheme))
        && rest[at..].contains('\u{FFFD}')
    {
        return true;
    }
    false
}

/// The address git on the machine goes to for `source`, after its own settings
/// (`url.*.insteadOf`) have had their say: what it may name when that fails.
/// Git contacts nothing to tell it. None when it cannot, or has no remote of
/// that name (any more).
#[cfg(test)]
fn address_there(runner: &dyn HostRunner, cwd: &str, source: Source) -> Option<String> {
    match address_lookup(runner, cwd, source) {
        AddressLookup::Found(url) | AddressLookup::Lossy(url) => Some(url),
        AddressLookup::Failed | AddressLookup::Unavailable => None,
    }
}

/// What git said when talking to `source` failed, to be shown: without what
/// may be secret in the address it went to, and in one that is given, however
/// git or the server wrote it. [`RunOutput::reason`] hides that only where it
/// finds an address. When the address cannot be had, without every word that
/// looks like a token. When a remote's name is unknown, git may have rewritten
/// it as an address or the remote may have been removed since, so both what is
/// secret in any rewritten address and words that look like tokens are hidden;
/// if that fallback lookup itself cannot answer, the raw error is withheld.
pub(crate) fn failed_with(
    runner: &dyn HostRunner,
    cwd: &str,
    source: Source,
    out: &RunOutput,
) -> String {
    // Its last part too: the repository's name is not told from a token.
    let without_of_url = |url: &str, clean: &str, bases: &[(&str, &[bool])]| {
        without_these_with_raw(&path_token_parts(url, true), &secret_values(url), clean, bases)
    };
    out.reason_without(|clean, bases| {
        // One that was stopped is not asked about: the machine may be gone.
        let said = match out.code.map(|_| address_lookup(runner, cwd, source)) {
            Some(AddressLookup::Found(url)) => without_of_url(&url, clean, bases),
            Some(AddressLookup::Lossy(url)) => {
                if lossy_url_has_corrupted_secret(&url) {
                    return UNCHECKED_HOST_ADDRESS.to_owned();
                }
                without_token_like_words(&without_of_url(&url, clean, bases))
            }
            Some(AddressLookup::Failed) => match source {
                Source::Remote(name) => match address_lookup(runner, cwd, Source::Address(name)) {
                    AddressLookup::Found(url) => {
                        without_token_like_words(&without_of_url(&url, clean, bases))
                    }
                    AddressLookup::Lossy(url) => {
                        if lossy_url_has_corrupted_secret(&url) {
                            return UNCHECKED_HOST_ADDRESS.to_owned();
                        }
                        without_token_like_words(&without_of_url(&url, clean, bases))
                    }
                    AddressLookup::Failed | AddressLookup::Unavailable => {
                        return UNCHECKED_HOST_ADDRESS.to_owned();
                    }
                },
                Source::Address(_) => without_token_like_words(clean),
            },
            Some(AddressLookup::Unavailable) | None => without_token_like_words(clean),
        };
        match source {
            Source::Remote(_) => said,
            Source::Address(url) => {
                without_these_with_raw(&token_parts(url), &secret_values(url), &said, bases)
            }
        }
    })
}

/// `said` with `…` for each word that looks like a token. A commit's name and
/// many a path look like one too. An address has been seen to
/// ([`without_secrets`]), but not what stands before it in one word with it.
fn without_token_like_words(said: &str) -> String {
    let is_between = |c: char| c.is_whitespace() || "'\"<>`()[]{},;".contains(c);
    let shown = |word: &str| {
        let (word, end) = word.split_at(word.trim_end_matches(is_between).len());
        let (word, address) = word.split_at(word.find("://").unwrap_or(word.len()));
        match looks_like_token(word) {
            true => format!("…{address}{end}"),
            false => format!("{word}{address}{end}"),
        }
    };
    said.split_inclusive(is_between).map(shown).collect()
}

/// What may be secret in an address besides its path: the password, the user
/// name if it is not a plain word (a token can stand in its place), and what is
/// given in the query and the fragment. That also with a space for each `+`,
/// which is how a server reads one there.
fn secret_values(url: &str) -> Vec<Cow<'_, str>> {
    let Some((scheme, rest)) = url.split_once("://") else {
        return Vec::new();
    };
    // A password can have a `?` in it, and a query an `@`: where the query
    // starts is a guess, so what each of them would give is looked for.
    let to_path = rest.split('/').next().unwrap_or_default();
    let queries = to_path.match_indices(['?', '#']).map(|(at, _)| at);
    let sign_ins: BTreeSet<&str> = queries
        .chain([to_path.len()])
        .filter_map(|end| Some(to_path[..end].rsplit_once('@')?.0))
        .collect();
    let mut values = Vec::new();
    for sign_in in sign_ins {
        let (user, password) = sign_in.split_once(':').unwrap_or((sign_in, ""));
        let is_word = user.len() < 16 && user.chars().all(|c| c.is_ascii_alphabetic());
        if !is_word && !is_over_ssh(scheme) {
            values.push(Cow::Borrowed(user));
        }
        values.push(Cow::Borrowed(password));
    }
    if !has_only_a_path(scheme) {
        let mut seen = BTreeSet::new();
        // A password can contain `?` or `#`, so the query may begin at the
        // first `?`/`#` overall, after `/`, or after `@` in the authority.
        let starts: BTreeSet<usize> = [
            rest.find(['?', '#']),
            rest.find('/').and_then(|slash| rest[slash..].find(['?', '#']).map(|i| slash + i)),
            to_path
                .rsplit_once('@')
                .and_then(|(sign_in, host)| host.find(['?', '#']).map(|i| sign_in.len() + 1 + i)),
        ]
        .into_iter()
        .flatten()
        .collect();
        for at in starts {
            for section in rest[at + 1..].split('#') {
                // `?` and `;` are literal inside a `&`-delimited query value on
                // many servers, while others also split on `;` (and nested URLs
                // contain `?`).
                let given = section.split('&').chain(section.split(['?', '&', ';']));
                for given in given {
                    let value = given.split_once('=').map_or(given, |(_, value)| value);
                    if !seen.insert(value) {
                        continue;
                    }
                    values.push(Cow::Borrowed(value));
                    let read = value.replace('+', " ");
                    // Nothing but spaces would be found in any message.
                    if read != value && !percent_decode(&read).trim().is_empty() {
                        values.push(Cow::Owned(read));
                    }
                }
            }
        }
    }
    values.retain(|value| !value.is_empty());
    values
}

/// Whether a remote's address looks like it has a token in its path. A machine
/// cannot clone without it, so the user is asked before one is given it.
pub fn may_hold_token(url: &str) -> bool {
    !token_parts(url).is_empty()
}

/// `said` with `…` for what may be secret in `url`, whichever of its characters
/// are written as `%XX` there. What looks like a token in its path is left out
/// as the part between slashes that it is, and with all of a line that names a
/// piece of it in another way, such as the value of `token=…` alone: where that
/// ends cannot be told. So is a line that has one of its [`secret_values`].
#[cfg(test)]
fn without_tokens_of(url: &str, said: &str) -> String {
    without_these_with_raw(&token_parts(url), &secret_values(url), said, &[])
}

/// Trim leading and trailing Unicode whitespace from a byte slice that may
/// contain invalid UTF-8 bytes inside it.
fn trim_unicode_whitespace_bytes(mut bytes: &[u8]) -> &[u8] {
    while let Some(chunk) = bytes.utf8_chunks().next() {
        let valid = chunk.valid();
        let trimmed = valid.trim_start();
        let dropped = valid.len() - trimmed.len();
        if dropped == 0 {
            break;
        }
        bytes = &bytes[dropped..];
    }
    while !bytes.is_empty() {
        let mut dropped = 0;
        for len in 1..=bytes.len().min(4) {
            if let Ok(s) = std::str::from_utf8(&bytes[bytes.len() - len..])
                && let Some(ch) = s.chars().next()
                && ch.len_utf8() == len
                && ch.is_whitespace()
            {
                dropped = len;
                break;
            }
        }
        if dropped == 0 {
            break;
        }
        bytes = &bytes[..bytes.len() - dropped];
    }
    bytes
}

/// Strip leading and trailing whitespace from a raw percent-encoded value,
/// whether written literally or as `%XX` UTF-8 escapes (such as `%20` or `%09`).
fn trim_encoded_whitespace(mut s: &str) -> &str {
    fn hex_byte(s: &str, at: usize) -> Option<u8> {
        let hex = s.get(at..at + 2)?;
        hex.bytes().all(|b| b.is_ascii_hexdigit()).then(|| u8::from_str_radix(hex, 16).ok())?
    }
    fn leading_percent_ws(s: &str) -> Option<usize> {
        let bytes = s.as_bytes();
        let mut buf = [0u8; 4];
        let mut n = 0;
        while n < 4 && bytes.get(n * 3) == Some(&b'%') {
            buf[n] = hex_byte(s, n * 3 + 1)?;
            n += 1;
            if let Ok(ch) = std::str::from_utf8(&buf[..n]) {
                return ch.chars().next().filter(|c| c.is_whitespace()).map(|_| n * 3);
            }
        }
        None
    }
    fn trailing_percent_ws(s: &str) -> Option<usize> {
        let bytes = s.as_bytes();
        let mut buf = [0u8; 4];
        let mut n = 0;
        while n < 4 && bytes.len() >= (n + 1) * 3 {
            let start = bytes.len() - (n + 1) * 3;
            if bytes[start] != b'%' {
                break;
            }
            let byte = hex_byte(s, start + 1)?;
            buf.copy_within(0..n, 1);
            buf[0] = byte;
            n += 1;
            if let Ok(ch) = std::str::from_utf8(&buf[..n]) {
                return ch.chars().next().filter(|c| c.is_whitespace()).map(|_| n * 3);
            }
        }
        None
    }
    loop {
        let trimmed = s.trim_start();
        if trimmed.len() != s.len() {
            s = trimmed;
            continue;
        }
        if let Some(len) = leading_percent_ws(s) {
            s = &s[len..];
            continue;
        }
        break;
    }
    loop {
        let trimmed = s.trim_end();
        if trimmed.len() != s.len() {
            s = trimmed;
            continue;
        }
        if let Some(len) = trailing_percent_ws(s) {
            s = &s[..s.len() - len];
            continue;
        }
        break;
    }
    s
}

/// Replace raw literal spaces and `%20` escapes with `+`, preserving other
/// `%XX` escapes (so `%2520` is never misread as `%20`).
fn form_encode_raw_spaces(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut changed = false;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b' ' {
            out.push('+');
            changed = true;
            i += 1;
        } else if bytes.get(i..i + 3) == Some(b"%20") {
            out.push('+');
            changed = true;
            i += 3;
        } else if bytes[i] == b'%'
            && i + 3 <= bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
        {
            out.push_str(&s[i..i + 3]);
            i += 3;
        } else {
            let Some(ch) = s[i..].chars().next() else {
                break;
            };
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    changed.then_some(out)
}

/// [`without_tokens_of`] for these parts of an address's path, and these
/// values. When `bases` are given (each a pre-redaction text and the mask of
/// its bytes that survived into `said`), any secret value that matched in any
/// base and still has bytes surviving in `said` (such as a URL-shaped password
/// whose query alone was turned into `?…`) also hides the line, while one
/// replaced whole (such as a sign-in inside the remote's own address) does not.
fn without_these_with_raw(
    parts: &[&str],
    values: &[Cow<'_, str>],
    said: &str,
    bases: &[(&str, &[bool])],
) -> String {
    if parts.is_empty() && values.is_empty() {
        return said.to_owned();
    }
    let either_way = |c: char| {
        let plain = c.to_string();
        let escaped: String = plain.bytes().map(|byte| format!("%{byte:02x}")).collect();
        let mut forms = vec![regex::escape(&plain), format!("(?i:{escaped})")];
        // A server can repeat a token inside JSON or another escaped string,
        // and Git's sideband pads lines (8 spaces or `\x1b[K`) and prefixes
        // each line of a multiline remote message with `remote: `.
        match c {
            '"' => forms.push(r#"\\""#.to_owned()),
            '\\' => forms.push(r"\\\\".to_owned()),
            '/' => forms.push(r"\\/".to_owned()),
            '\'' => forms.push(r"\\'".to_owned()),
            '\x08' => forms.push(r"\\b".to_owned()),
            '\x0c' => forms.push(r"\\f".to_owned()),
            '\n' => {
                forms[0] = r"(?: *|\x1b\[K)\r?\n(?:remote: ?)?".to_owned();
                forms.push(r"\\n".to_owned());
            }
            '\r' => {
                forms[0] = r"(?: *|\x1b\[K)\r(?:remote: ?)?".to_owned();
                forms.push(r"\\r".to_owned());
            }
            '\t' => forms.push(r"\\t".to_owned()),
            _ => {}
        }
        let mut utf16 = [0u16; 2];
        let unicode: String =
            c.encode_utf16(&mut utf16).iter().map(|unit| format!(r"\\u(?i:{unit:04x})")).collect();
        forms.push(unicode);
        format!("(?:{})", forms.join("|"))
    };
    let way = |text: &str| text.chars().map(either_way).collect::<String>();
    // Match decoded raw bytes so non-UTF-8 percent escapes (e.g. `%FF`) match
    // in any hex case as well as lossy UTF-8 replacement (`U+FFFD` / `%ef%bf%bd`).
    let way_bytes = |bytes: &[u8]| {
        let mut pattern = String::new();
        for chunk in bytes.utf8_chunks() {
            for c in chunk.valid().chars() {
                pattern.push_str(&either_way(c));
            }
            let invalid = chunk.invalid();
            if !invalid.is_empty() {
                let escaped: String = invalid.iter().map(|byte| format!("%{byte:02x}")).collect();
                pattern.push_str(&format!("(?:(?i:{escaped})|\u{FFFD}|(?i:%ef%bf%bd))"));
            }
        }
        pattern
    };
    // Escape an as-written string while matching `%HH` hex escapes case-insensitively.
    let escape_percent_ci = |text: &str| {
        let bytes = text.as_bytes();
        let mut pattern = String::new();
        let mut at = 0;
        while at < bytes.len() {
            if bytes[at] == b'%'
                && let Some(hex) = text.get(at + 1..at + 3)
                && hex.bytes().all(|b| b.is_ascii_hexdigit())
            {
                pattern.push_str(&format!("(?i:%{})", hex.to_ascii_lowercase()));
                at += 3;
                continue;
            }
            let ch = text[at..].chars().next().expect("valid utf-8 boundary");
            pattern.push_str(&regex::escape(&ch.to_string()));
            at += ch.len_utf8();
        }
        pattern
    };
    let read_parts: BTreeSet<String> = parts.iter().map(|part| percent_decode(part)).collect();
    let decoded_parts: BTreeSet<Vec<u8>> =
        parts.iter().map(|part| percent_decode_bytes(part)).collect();
    let mut read_values: BTreeSet<String> =
        values.iter().map(|value| percent_decode(value)).collect();
    let mut decoded_values: BTreeSet<Vec<u8>> =
        values.iter().map(|value| percent_decode_bytes(value)).collect();
    // A server can trim spaces from a value's ends (including a `+` in a query)
    // before repeating it, and may re-encode interior spaces as `+`. Keep the
    // untrimmed form too, and skip shorter trimmed values that would match
    // unrelated lines.
    let trimmed_read: Vec<String> = read_values
        .iter()
        .filter_map(|value| {
            let trimmed = value.trim();
            (trimmed.len() != value.len() && trimmed.chars().count() >= 8).then_some(trimmed)
        })
        .flat_map(|trimmed| {
            let plus = trimmed.contains(' ').then(|| trimmed.replace(' ', "+"));
            [Some(trimmed.to_owned()), plus].into_iter().flatten()
        })
        .collect();
    read_values.extend(trimmed_read);
    let trimmed_bytes: Vec<Vec<u8>> = decoded_values
        .iter()
        .flat_map(|bytes| {
            [bytes.trim_ascii(), trim_unicode_whitespace_bytes(bytes)]
                .into_iter()
                .filter(|trimmed| {
                    trimmed.len() != bytes.len()
                        && String::from_utf8_lossy(trimmed).chars().count() >= 8
                })
                .map(|trimmed| trimmed.to_vec())
        })
        .collect();
    decoded_values.extend(trimmed_bytes);
    let raw_values: BTreeSet<Cow<'_, str>> = values
        .iter()
        .flat_map(|value| {
            let raw = value.as_ref();
            let trimmed = trim_encoded_whitespace(raw);
            let keep_trimmed =
                trimmed.len() != raw.len() && percent_decode(trimmed).trim().chars().count() >= 8;
            let trimmed_plus =
                keep_trimmed.then(|| form_encode_raw_spaces(trimmed)).flatten().map(Cow::Owned);
            [Some(Cow::Borrowed(raw)), keep_trimmed.then_some(Cow::Borrowed(trimmed)), trimmed_plus]
                .into_iter()
                .flatten()
        })
        .collect();
    // Multiline secrets can be split across Git's per-line prefixes (such as `remote: `).
    let value_lines: BTreeSet<&[u8]> = decoded_values
        .iter()
        .filter(|bytes| bytes.iter().any(|&b| b == b'\n' || b == b'\r'))
        .flat_map(|bytes| bytes.split(|&b| b == b'\n' || b == b'\r'))
        .filter(|line| !String::from_utf8_lossy(line).trim().is_empty())
        .collect();
    let runs: BTreeSet<&str> = read_parts.iter().flat_map(|part| mixed_runs(part)).collect();
    let part_pieces: Vec<String> = runs.into_iter().map(way).collect();
    let value_pieces: Vec<String> = decoded_values
        .iter()
        .map(|bytes| way_bytes(bytes))
        .chain(value_lines.iter().map(|line| way_bytes(line)))
        .chain(read_values.iter().map(|value| way(value)))
        .chain(raw_values.iter().map(|value| escape_percent_ci(value)))
        .collect();
    let as_written = parts.iter().map(|part| escape_percent_ci(part));
    let whole: Vec<String> =
        decoded_parts.iter().map(|part| way_bytes(part)).chain(as_written).collect();
    let whole = Regex::new(&format!("(?:/(?:{}))+/", whole.join("|")));
    let part_piece = match part_pieces.is_empty() {
        true => Ok(None),
        false => Regex::new(&part_pieces.join("|")).map(Some),
    };
    let value_piece = match value_pieces.is_empty() {
        true => Ok(None),
        false => Regex::new(&value_pieces.join("|")).map(Some),
    };
    let (Ok(whole), Ok(part_piece), Ok(value_piece)) = (whole, part_piece, value_piece) else {
        return "…".to_owned();
    };
    let redact = |text: &str| match text.ends_with('\n') {
        true => "…\n".to_owned(),
        false => "…".to_owned(),
    };
    let survives_in_raw = |raw_slice: &str, surviving: &[bool]| -> bool {
        value_piece.as_ref().is_some_and(|re| {
            re.find_iter(raw_slice).any(|m| surviving[m.start()..m.end()].iter().any(|&kept| kept))
        })
    };
    let has_value = |line: &str, raw_lines: &[(&str, &[bool])]| {
        value_piece.as_ref().is_some_and(|re| re.is_match(line))
            || raw_lines.iter().any(|&(raw_slice, surv)| survives_in_raw(raw_slice, surv))
    };
    let has_part = |line: &str| part_piece.as_ref().is_some_and(|re| re.is_match(line));
    // Check values against the unmasked text first so replacing a path token
    // with `/…/` cannot hide part of a password or query value that overlaps it.
    let mask_whole = !parts.is_empty() && !read_parts.iter().any(|part| part.contains('/'));
    let redact_line = |line: &str, raw_lines: &[(&str, &[bool])]| {
        if has_value(line, raw_lines) {
            return redact(line);
        }
        let line = match mask_whole {
            true => whole.replace_all(line, "/…/"),
            false => Cow::Borrowed(line),
        };
        match has_part(&line) {
            true => redact(&line),
            false => line.into_owned(),
        }
    };
    // A path token with a line break can carry a non-mixed line onto the next
    // line, so hide the whole output when it matches. Multiline secret values
    // already match each non-blank line in `value_lines`, so they are checked
    // per line below and keep unrelated Git diagnostics intact.
    if read_parts.iter().any(|text| text.contains(['\n', '\r'])) {
        return redact_line(said, bases);
    }
    let said_newlines = said.bytes().filter(|&b| b == b'\n').count();
    let aligned_bases: Vec<Vec<(&str, &[bool])>> = bases
        .iter()
        .filter(|&&(text, _)| text.bytes().filter(|&b| b == b'\n').count() == said_newlines)
        .map(|&(text, surviving)| {
            let mut offset = 0;
            text.split_inclusive('\n')
                .map(|raw_line| {
                    let end = offset + raw_line.len();
                    let surv = &surviving[offset..end];
                    offset = end;
                    (raw_line, surv)
                })
                .collect()
        })
        .collect();
    let mut line_bases = Vec::with_capacity(aligned_bases.len());
    said.split_inclusive('\n')
        .enumerate()
        .map(|(idx, line)| {
            line_bases.clear();
            for base_lines in &aligned_bases {
                if let Some(&entry) = base_lines.get(idx) {
                    line_bases.push(entry);
                }
            }
            redact_line(line, &line_bases)
        })
        .collect()
}

/// A remote's address as it is shown: without what in it is, or may be, secret.
pub fn shown_address(url: &str) -> String {
    let url = without_sign_in(url);
    let tokens = token_parts(&url);
    let is_token = |part: &str| {
        !part.is_empty() && tokens.iter().any(|token| token.split(['?', '#']).next() == Some(part))
    };
    let (address, asked) = match url.find(['?', '#']) {
        Some(at) if url[at..].starts_with('#') => (&url[..at], "#…"),
        Some(at) => (&url[..at], "?…"),
        None => (url.as_str(), ""),
    };
    let parts = address.split('/').map(|part| if is_token(part) { "…" } else { part });
    parts.collect::<Vec<_>>().join("/") + asked
}

/// Tells a remote's exact address from any other, port and all, without
/// saying what it is: a token can be anywhere in one.
pub fn remote_fingerprint(url: &str) -> String {
    let address = without_sign_in(url);
    hex::encode(Sha256::digest(address.as_bytes()))
}

/// Names the repository a remote's address leads to without giving the address
/// away, for `hosts.json`: a token can be anywhere in one. Two are equal when
/// [`same_remote`] says their addresses are.
///
/// Ids saved before TEM-148 of remotes on IPv6 servers match nothing now. They
/// are not to be accepted: one stood for the same path on many servers. Where the
/// clone can be asked for its remote instead, see [`Self::may_be_of`].
///
/// Up to TEM-170 an id was the digest of the address in small letters. It still is
/// on servers that ignore capitals. For others it is `exact:`, that digest, `:` and
/// the digest with its capitals, so that one saved before is known for what it is:
/// it stands for every way to write the path ([`Self::may_be`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteId(String);

impl RemoteId {
    /// None for an address that names nothing another machine can reach.
    pub fn of(url: &str) -> Option<RemoteId> {
        let name = normalize_remote_url(url)?;
        let digest = |name: &str| hex::encode(Sha256::digest(name.as_bytes()));
        let small = digest(&name.to_ascii_lowercase());
        Some(RemoteId(match ignores_capitals(&name) {
            true => small,
            false => format!("exact:{small}:{}", digest(&name)),
        }))
    }

    /// The id that was saved up to TEM-170 for what `self` stands for, if another.
    fn before_capitals(&self) -> Option<&str> {
        Some(self.0.strip_prefix("exact:")?.split_once(':')?.0)
    }

    /// Whether this id, on record, is `now`, or was saved before capitals counted
    /// and can be: then only the clone's own remote tells.
    pub fn may_be(&self, now: &RemoteId) -> bool {
        self == now || now.before_capitals() == Some(&self.0)
    }

    /// Whether a clone with this on record is worth asking for its remote, to see
    /// if it is `url`. That is not yet to say it is: on an IPv6 server the id can
    /// be from before TEM-148, and is not gone by. On others it can be from before
    /// TEM-170, and says nothing of capitals.
    pub fn may_be_of(&self, url: &str) -> bool {
        let is_on_ipv6 = || normalize_remote_url(url).is_some_and(|name| name.starts_with('['));
        Self::of(url).is_some_and(|id| self.may_be(&id)) || is_on_ipv6()
    }

    /// What is saved of the remote a clone on a machine has. One that names
    /// nothing elsewhere is saved too, as an id [`Self::of`] never gives: it can
    /// have taken the place of one that did. It is another one for each such
    /// address, as each is another repository on that machine.
    pub fn of_clone(url: &str) -> RemoteId {
        Self::of(url).unwrap_or_else(|| RemoteId(format!("there:{}", remote_fingerprint(url))))
    }
}

/// A remote's address in a form two machines agree on: `host/owner/repo`,
/// whichever of `git@host:owner/repo.git`, `ssh://git@host/owner/repo` and
/// `https://host/owner/repo` each was given. None for a path on the
/// machine itself, which names nothing another machine can reach.
pub fn normalize_remote_url(url: &str) -> Option<String> {
    let url = url.trim();
    let (host, path) = match url.split_once("://") {
        Some((scheme, rest)) => {
            if scheme.eq_ignore_ascii_case("file") {
                return None;
            }
            let (authority, path) = rest.split_once('/')?;
            let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
            // A port is how it is reached, not what it is.
            (without_port(host), path)
        }
        None => {
            // scp form: `user@host:path`. A drive letter or a plain path is not one.
            let (authority, path) = split_scp_form(url)?;
            if authority.contains('/') || authority.len() < 2 {
                return None;
            }
            (authority.rsplit_once('@').map_or(authority, |(_, host)| host), path)
        }
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path).trim_end_matches('/');
    if host.is_empty() || path.is_empty() {
        return None;
    }
    // An IPv6 address can be written in many ways, with brackets or without.
    let host = match host.trim_start_matches('[').trim_end_matches(']').parse::<Ipv6Addr>() {
        Ok(address) => format!("[{address}]"),
        Err(_) => host.to_ascii_lowercase(),
    };
    Some(format!("{host}/{path}"))
}

/// A server's name without its port. The colons of an IPv6 address are its own,
/// in brackets (`[2001:db8::1]:22`) or, as git takes it too, without.
fn without_port(host: &str) -> &str {
    let after_address = host.rfind(']').unwrap_or(0);
    match host[after_address..].split_once(':') {
        Some((_, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => {
            &host[..host.len() - port.len() - 1]
        }
        _ => host,
    }
}

/// The two sides of the colon in `user@host:path`. It is the one after the
/// bracket where the host is an IPv6 address: `user@[2001:db8::1]:path`.
fn split_scp_form(url: &str) -> Option<(&str, &str)> {
    let (authority, path) = url.split_once(':')?;
    if !authority.contains('[') {
        return Some((authority, path));
    }
    let end = url.find("]:")? + 1;
    Some((&url[..end], &url[end + 1..]))
}

/// Servers known to take a repository's path in any capitals, by each name they
/// are reached at. On any other, `team/App` and `team/app` can be two repositories.
const IGNORE_CAPITALS: [&str; 8] = [
    "github.com",
    "ssh.github.com",
    "gitlab.com",
    "altssh.gitlab.com",
    "bitbucket.org",
    "altssh.bitbucket.org",
    "codeberg.org",
    // GitHub Enterprise Cloud: each company has a name of its own under it.
    ".ghe.com",
];

/// Whether the server of a [`normalize_remote_url`] does. Its name can end in the
/// dot that DNS has at the end of every name.
fn ignores_capitals(name: &str) -> bool {
    let host = name.split('/').next().unwrap_or_default();
    let host = host.strip_suffix('.').unwrap_or(host);
    IGNORE_CAPITALS.iter().any(|known| match known.starts_with('.') {
        true => host.ends_with(known),
        false => host == *known,
    })
}

/// The one name of the repository at `url`: [`normalize_remote_url`], in small
/// letters where its server does not tell capitals apart. Not to be shown, or
/// cloned from.
fn repository_name(url: &str) -> Option<String> {
    let name = normalize_remote_url(url)?;
    Some(if ignores_capitals(&name) { name.to_ascii_lowercase() } else { name })
}

/// Whether two remotes' addresses name the same repository. Paths that differ in
/// capitals do only on a server known to ignore them: taking two repositories for
/// one can put work in the wrong clone, while taking one for two only leaves a
/// clone without its link.
pub fn same_remote(a: &str, b: &str) -> bool {
    repository_name(a).is_some_and(|a| repository_name(b) == Some(a))
}

/// What a folder on a machine turned out to be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoProbe {
    /// The main checkout of the repository the folder is in.
    pub main: String,
    /// The top of the working copy the folder is in: `main`, or one of
    /// its worktrees.
    pub toplevel: String,
    /// The address of `origin`, or of the only remote, without the sign-in it
    /// may carry, which is that machine's. None as well for one that is not a
    /// line of text: it could not be told from others.
    pub origin: Option<String>,
}

/// The path that is all a program printed, without the end of its line: `\n`
/// alone, on Windows too. A folder's name can have a line break in it, and end
/// in one, in a `\r` or in a space.
fn printed_path(printed: &str) -> &str {
    printed.strip_suffix('\n').unwrap_or(printed)
}

/// The directory's own name for itself, links resolved, as git reports
/// paths. `cd` alone would take `link/..` for the folder `link` is in, not the
/// one above where it leads.
const PHYSICAL_SCRIPT: &str = "cd -P -- \"$1\" && pwd -P";

/// Ask whether a folder is in a git repository, and which. `Ok(None)`
/// when it is not one (or is bare, or a submodule's): a plain folder. `Err`
/// when git could not tell: it was too slow, or cannot read the repository.
pub fn probe_repo(runner: &dyn HostRunner, dir: &str) -> Result<Option<RepoProbe>, String> {
    // What kept a command from being run at all can name an address too.
    read_repo(runner, dir).map_err(|error| redact_host_path_error(dir, &error))
}

fn read_repo(runner: &dyn HostRunner, dir: &str) -> Result<Option<RepoProbe>, String> {
    let Some(Top { toplevel, main: Some(main) }) = read_top(runner, dir)? else {
        return Ok(None);
    };
    let origin = read_remote(runner, dir)?;
    Ok(Some(RepoProbe { main, toplevel, origin }))
}

/// The working copy a folder is in, as git names it.
struct Top {
    /// The folder at its top.
    toplevel: String,
    /// The main checkout of its repository. `None` when that has none: it is
    /// bare, or a submodule's.
    main: Option<String>,
}

/// The working copy a folder is in, whatever its repository is. `Ok(None)` and
/// `Err` are as [`probe_repo`] has them.
fn read_top(runner: &dyn HostRunner, dir: &str) -> Result<Option<Top>, String> {
    // One at a time: where one path ends and the next begins cannot be told
    // when a name has a line break in it.
    let Some(toplevel) = ask_for_path(runner, dir, "--show-toplevel")? else {
        return Ok(None);
    };
    let Some(common) = ask_for_path(runner, dir, "--git-common-dir")? else {
        return Ok(None);
    };
    // The main checkout holds the repository's `.git` directory.
    let main = common.strip_suffix("/.git").map(whole_drive);
    let main = main.filter(|main| is_full_path_there(main)).map(|main| main.to_owned());
    Ok(Some(Top { toplevel, main }))
}

/// The address of the remote of the clone at `main`, as [`RepoProbe::origin`]
/// has it: a worktree of it can have another. It is told as well for a clone
/// with `core.bare` on, whose worktrees alone are used and which
/// [`probe_repo`] takes for none. `Err` when git could not tell.
pub fn remote_of_clone(runner: &dyn HostRunner, main: &str) -> Result<Option<String>, String> {
    read_remote(runner, main).map_err(|error| redact_host_path_error(main, &error))
}

fn read_remote(runner: &dyn HostRunner, dir: &str) -> Result<Option<String>, String> {
    let remote = tracked_remote(runner, dir)?;
    match remote.as_deref() {
        // As configured, not as `insteadOf` rewrites it: the address the
        // repository is known by, which another machine's will match.
        Some(remote) => {
            let key = format!("remote.{remote}.url");
            let url = git(runner, dir, &["config", "--null", "--get-all", &key], QUICK)?;
            match url.code {
                None => return Err("git config took too long".to_owned()),
                // 1 is for one that is not set.
                Some(0 | 1) => {}
                Some(_) => return Err(format!("git config failed: {}", url.reason())),
            }
            if url.truncated {
                return Err("git config said too much".to_owned());
            }
            let printed = printed_remote_url(&url.stdout).filter(|_| !url.stdout_lossy);
            Ok(printed.map(|url| without_sign_in(&url)))
        }
        None => Ok(None),
    }
}

/// Has `git rev-parse` print full paths. A git before 2.31 does not know it, and
/// does not refuse it either: it prints it back, as a line before the path.
const FULL_PATHS: &str = "--path-format=absolute";

/// Ask `git rev-parse` for one full path. `Ok(None)` when `dir` is not in a
/// working copy, `Err` when git could not tell.
fn ask_for_path(runner: &dyn HostRunner, dir: &str, which: &str) -> Result<Option<String>, String> {
    // In English, to be told apart below.
    let ask = ["env", "LC_ALL=C", "git", "rev-parse", FULL_PATHS, which];
    let out = runner.run(&ask, Some(dir), QUICK)?;
    if !out.succeeded() {
        let reason = out.reason();
        let is_plain = [
            "not a git repository",
            // A worktree whose repository is gone, as git 2.56 puts it.
            "gitfile does not point to a valid repository",
            "this operation must be run in a work tree",
        ];
        // How it starts: a folder it goes on to name can be called anything.
        let fatal = reason.lines().find_map(|line| line.strip_prefix("fatal: "));
        let is_plain = fatal.is_some_and(|said| is_plain.iter().any(|way| said.starts_with(way)));
        return match out.code {
            None => Err("git rev-parse took too long".to_owned()),
            Some(_) if is_plain => Ok(None),
            Some(_) if reason.is_empty() => Err("git rev-parse failed".to_owned()),
            Some(_) => Err(reason),
        };
    }
    out.require_complete_utf8("git rev-parse")?;
    let printed = printed_path(&out.stdout);
    let after_option = printed.strip_prefix(FULL_PATHS).and_then(|rest| rest.strip_prefix('\n'));
    match after_option {
        None => Ok(Some(printed.to_owned())),
        // Before 2.5 it does not know what it is asked for either.
        Some(path) if path == which => {
            Err("The host's Git is too old to have worktrees. Install a newer one there".to_owned())
        }
        // One it gives in full has its links resolved, as a newer one's has.
        Some(path) if is_full_path_there(path) => Ok(Some(path.to_owned())),
        Some(path) => physical(runner, &join_remote_path(dir, path)).map(Some),
    }
}

/// Ask git about the repository whose main checkout `repo` should be, itself
/// or through a link. `Ok(None)` when the host answered that it is not one
/// (missing, not a directory, plain folder, or a worktree of another checkout);
/// `Err` when the host could not be asked (including permission errors).
pub fn probe_main_checkout_if_present(
    runner: &dyn HostRunner,
    repo: &str,
) -> Result<Option<RepoProbe>, String> {
    match probe_repo(runner, repo) {
        Ok(Some(probe)) => Ok(leads_to(runner, repo, &probe.main)?.then_some(probe)),
        Ok(None) => Ok(None),
        Err(error) => {
            // Only ask whether the folder is gone after running git in it failed:
            // a present checkout at its canonical path never puts `repo` in argv,
            // and `is_there` distinguishes missing/non-directory from permission errors.
            if is_there(runner, repo) == Ok(Some(false)) {
                return Ok(None);
            }
            Err(error)
        }
    }
}

/// Ask git about the repository whose main checkout `repo` should be, itself
/// or through a link. `Err` when it is not one, such as when a worktree of
/// another checkout has taken its place.
pub fn probe_main_checkout(runner: &dyn HostRunner, repo: &str) -> Result<RepoProbe, String> {
    if let Some(probe) = probe_repo(runner, repo)?
        && leads_to(runner, repo, &probe.main)?
    {
        return Ok(probe);
    }
    Err(format!("{} is not a Git repository's main checkout", shown_host_path(repo)))
}

/// Ask git about a clone Tempest remembers, for a worktree nobody chose it for.
/// `Err` when it is not to be used, as another project can have been put at its
/// path since. Its remote has to be the repository's, `ours`, or the one on
/// record. That is another one where the user linked the clone on purpose, or
/// has chosen its host for a worktree since its remote changed. With none on
/// record, the link is all there is to go by.
pub fn probe_same_clone(
    runner: &dyn HostRunner,
    clone: &HostRepo,
    ours: Option<&str>,
) -> Result<RepoProbe, String> {
    let probe = probe_main_checkout(runner, &clone.path)?;
    let now = probe.origin.as_deref();
    let is_ours = now.zip(ours).is_some_and(|(now, ours)| same_remote(now, ours));
    let is_on_record = clone.origin.as_ref().zip(now).is_some_and(|(on_record, now)| {
        let id = RemoteId::of_clone(now);
        // Saved before capitals counted, it does not tell the repository's own
        // remote from one that differs from it in these alone.
        let is_mistakable =
            || ours.and_then(RemoteId::of).is_some_and(|ours| on_record.may_be(&ours));
        *on_record == id || (on_record.may_be(&id) && !is_mistakable())
    });
    if is_ours || clone.origin.is_none() || is_on_record {
        return Ok(probe);
    }
    // Its address is not said: it can have that machine's token in it.
    let path = one_line(&clone.path);
    let host_name = one_line(&clone.machine);
    Err(match now {
        Some(_) => format!(
            "{path} has another remote than it had, and may be another project now. If it is \
             still the right clone, choose {host_name} in New Worktree and make one worktree \
             there, and Tempest chooses it again"
        ),
        None => format!(
            "{path} no longer has a remote it can be known by, and may be another project now. \
             Tempest chooses it again once its origin is this repository's, or the one it had"
        ),
    })
}

/// Whether `path` is the directory git calls `real`: git resolves the links
/// in what it reports, and a path that was kept can go through one.
pub fn leads_to(runner: &dyn HostRunner, path: &str, real: &str) -> Result<bool, String> {
    Ok(path == real || physical(runner, path)? == real)
}

/// Prints the first of the other paths that leads to the directory `$1`, given
/// as [`PHYSICAL_SCRIPT`] names it. The dot keeps a line break its name ends in.
const FIND_KEPT_SCRIPT: &str = "\
real=$1
shift
for kept; do
  there=$(cd -P -- \"$kept\" 2>/dev/null && pwd -P && echo .)
  if [ \"$there\" = \"$real
.\" ]; then printf '%s\\n' \"$kept\"; exit 0; fi
done
exit 1";

/// The path among `kept`, those that main checkouts on a machine are kept by,
/// which leads to the directory git calls `main`: a clone can have been moved,
/// and a link left in its place. `main` itself if none does. `Err` when the
/// machine did not say: `main` can then be there by another path.
pub fn kept_main(runner: &dyn HostRunner, kept: &[String], main: &str) -> Result<String, String> {
    if kept.is_empty() || kept.iter().any(|kept| kept == main) {
        return Ok(main.to_owned());
    }
    let mut ask = vec!["/bin/sh", "-c", FIND_KEPT_SCRIPT, "_", main];
    ask.extend(kept.iter().map(String::as_str));
    let out = runner.run(&ask, None, QUICK).map_err(|error| without_secrets(&error))?;
    match out.code {
        Some(0) => {
            out.require_complete_utf8("pwd -P")?;
            let found = printed_path(&out.stdout);
            let found = kept.iter().find(|kept| *kept == found);
            found.cloned().ok_or_else(|| "The host named another folder".to_owned())
        }
        Some(1) => Ok(main.to_owned()),
        Some(_) => Err(out.reason()),
        None => Err("Finding out where the folders lead took too long".to_owned()),
    }
}

/// The remote a repository on a machine is known by: `origin`, or the
/// only remote it has. None when it has none, or several and no `origin`.
fn tracked_remote(runner: &dyn HostRunner, dir: &str) -> Result<Option<String>, String> {
    let remotes = git_ok(runner, dir, &["remote"], QUICK)?;
    let names: Vec<&str> = remotes.lines().map(str::trim).filter(|n| !n.is_empty()).collect();
    Ok(if names.contains(&"origin") {
        Some("origin".to_owned())
    } else if let [only] = names.as_slice() {
        Some((*only).to_owned())
    } else {
        None
    })
}

/// What `git worktree list --porcelain` prints about `repo`, and what its lines
/// end in: NUL, or from a git before 2.36, which has no `-z`, a line break. A
/// path that has a line break in it is not told from other lines then.
fn printed_worktrees(runner: &dyn HostRunner, repo: &str) -> Result<(String, char), String> {
    let list = ["worktree", "list", "--porcelain", "-z"];
    let out = git(runner, repo, &list, QUICK)?;
    // An option it does not know. What it says of that is in its own language.
    if out.code == Some(129) {
        return Ok((git_ok(runner, repo, &list[..3], QUICK)?, '\n'));
    }
    Ok((printed_by("worktree", out)?, '\0'))
}

/// Read `git worktree list --porcelain`, whose lines end in `end`: each working
/// copy and the branch it has out. Bare entries and ones git calls prunable
/// (their directory is gone) are left out.
fn parse_worktree_list(text: &str, end: char) -> Vec<ListedHostWorktree> {
    let mut found = Vec::new();
    for block in text.split(&format!("{end}{end}")) {
        let mut path = None;
        let mut branch = None;
        let mut usable = true;
        for line in block.split_terminator(end) {
            if let Some(rest) = line.strip_prefix("worktree ") {
                path = Some(rest.to_owned());
            } else if let Some(rest) = line.strip_prefix("branch ") {
                branch = Some(rest.strip_prefix("refs/heads/").unwrap_or(rest).to_owned());
            } else if line == "bare" || line.starts_with("prunable") {
                usable = false;
            }
        }
        if let Some(path) = path.filter(|path| usable && is_full_path_there(path)) {
            found.push(ListedHostWorktree { path, branch });
        }
    }
    found
}

/// Run in a repository, with the paths of its worktrees: prints a line for each,
/// its place counted from 0 and then `other` if there is a working copy of another
/// repository there, or `-`. All at once, as looking at one can hang. The first
/// test, of a `.git` file as git writes it, starts no program: this is asked
/// with each listing. The dots keep the line breaks that a folder's name ends in. A
/// folder that is only inside a working copy, whose way up is not empty, and one
/// that git does not tell about are not another's.
const OF_OTHERS_SCRIPT: &str = "\
nl='
'
ours=$(git rev-parse --path-format=absolute --git-common-dir && echo .) || exit 2
ours=${ours%\"$nl.\"}
[ -d \"$ours\" ] || exit 0
is_others() {
  [ -e \"$1/.git\" ] || return 1
  line=
  [ -f \"$1/.git\" ] && { IFS= read -r line < \"$1/.git\"; } 2>/dev/null
  case $line in \"gitdir: $ours/worktrees/\"*) return 1 ;; esac
  said=$(git -C \"$1\" rev-parse --show-cdup --path-format=absolute --git-common-dir \
    2>/dev/null && echo .) || return 1
  case $said in \"$nl\"*) ;; *) return 1 ;; esac
  theirs=${said#\"$nl\"}
  theirs=${theirs%\"$nl.\"}
  [ -d \"$theirs\" ] && ! [ \"$theirs\" -ef \"$ours\" ]
}
at=0
for tree; do
  { if is_others \"$tree\"; then echo \"$at other\"; else echo \"$at -\"; fi; } &
  at=$((at + 1))
done
wait
exit 0";

/// How many worktrees [`OF_OTHERS_SCRIPT`] is given, which starts a process or two
/// for each.
const WHOSE_AT_ONCE: usize = 32;

/// Which of the worktrees at `paths`, that git lists for `repo`, are another
/// repository's by now, and of which the machine did not tell `within` this time.
/// `Err` when it was not reached.
fn others_among(
    runner: &dyn HostRunner,
    repo: &str,
    paths: &[&str],
    within: Duration,
) -> Result<(BTreeSet<String>, BTreeSet<String>), String> {
    let (mut others, mut unsure) = (BTreeSet::new(), BTreeSet::new());
    if paths.is_empty() {
        return Ok((others, unsure));
    }
    let ask = |argv: &[&str]| {
        runner.run(argv, Some(repo), within).map_err(|error| without_secrets(&error))
    };
    let mut argv = vec!["/bin/sh", "-c", OF_OTHERS_SCRIPT, "_"];
    argv.extend(paths);
    let out = ask(&argv)?;
    // A git that is too old to be asked names no folder, and does not fail.
    if out.succeeded() && out.stdout.is_empty() {
        return Ok((others, unsure));
    }
    // Without the end of a line that was cut off.
    let whole = out.stdout.rsplit_once('\n').map_or("", |(whole, _)| whole);
    let told: BTreeMap<usize, bool> = whole
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter_map(|(at, whose)| Some((at.parse().ok()?, whose == "other")))
        .collect();
    // Not a copy of the folder of another one's worktree, which is no worktree of
    // that one either. It can be gone by now, so it is not run there.
    let own = "cd -- \"$1\" || exit 2; exec /bin/sh -c \"$2\"";
    for (at, path) in paths.iter().enumerate() {
        match told.get(&at) {
            Some(true) => match ask(&["/bin/sh", "-c", own, "_", path, IS_OWN_SCRIPT])?.code {
                Some(0) => _ = others.insert((*path).to_owned()),
                Some(1) => {}
                _ => _ = unsure.insert((*path).to_owned()),
            },
            Some(false) => {}
            // In time, or at all: the machine can be short of processes.
            None => _ = unsure.insert((*path).to_owned()),
        }
    }
    Ok((others, unsure))
}

/// Ask once more, and for longer, about the worktree at `path` alone if the
/// machine did not tell whose it is when `listing` was asked for: before something
/// is done with it. `Err` when it does not tell now either.
pub fn ask_whose(
    runner: &dyn HostRunner,
    repo: &str,
    listing: &mut HostListing,
    path: &str,
) -> Result<(), String> {
    if !is_unsure(listing, path) {
        return Ok(());
    }
    let (others, unsure) = others_among(runner, repo, &[path], QUICK)?;
    if unsure.contains(path) {
        return Err(not_told(path));
    }
    if others.contains(path) {
        listing.unsure.retain(|worktree| worktree.path != path);
    } else {
        listing.is_known(path);
    }
    Ok(())
}

/// Leave out the worktrees git lists for `repo` where there is one of another
/// repository, or another clone, by now. Git goes on listing a worktree whose
/// folder was deleted when it is locked, and any whose path has a `.git` again,
/// whoever made that. One whose folder is just gone stays: a locked one can be on
/// a disk that is not connected. Returns those the machine did not tell about in
/// time, which are left out too, as on a network disk that hangs: git does not look
/// there for a locked one, and the others are to be listed all the same.
fn leave_out_others(
    runner: &dyn HostRunner,
    repo: &str,
    main: Option<&str>,
    worktrees: &mut Vec<ListedHostWorktree>,
) -> Result<Vec<ListedHostWorktree>, String> {
    // Git answered in the main checkout, or beside it.
    let linked = worktrees.iter().map(|worktree| worktree.path.as_str());
    let linked: Vec<&str> = linked.filter(|path| Some(*path) != main).collect();
    let (mut others, mut unsure) = (BTreeSet::new(), BTreeSet::new());
    for some in linked.chunks(WHOSE_AT_ONCE) {
        let (theirs, untold) = others_among(runner, repo, some, WHOSE)?;
        others.extend(theirs);
        unsure.extend(untold);
    }
    worktrees.retain(|worktree| !others.contains(&worktree.path));
    let is_unsure = |worktree: &ListedHostWorktree| unsure.contains(&worktree.path);
    let (unsure, sure) = std::mem::take(worktrees).into_iter().partition(is_unsure);
    *worktrees = sure;
    Ok(unsure)
}

/// The working copies of the repository whose main checkout is `repo`, without
/// those of its worktrees that another repository has one in place of.
///
/// Git lists them with links resolved, the main checkout first. When `repo` is
/// not among them, it goes through a link (the clone was moved, and a link left
/// in its place), and the listing says which of them is the main checkout.
pub fn list_worktrees(runner: &dyn HostRunner, repo: &str) -> Result<HostListing, String> {
    let asked = Instant::now();
    let (text, end) = printed_worktrees(runner, repo)?;
    let answered = Instant::now();
    let mut worktrees = parse_worktree_list(&text, end);
    let main = text.split(end).next().and_then(|line| line.strip_prefix("worktree "));
    let unsure = leave_out_others(runner, repo, main, &mut worktrees)?;
    let is_listed = |path: &str| worktrees.iter().any(|worktree| worktree.path == path);
    // Not one that is left out: a bare repository has no main checkout.
    let moved = match main.filter(|main| is_listed(main) && !is_listed(repo)) {
        Some(main) => {
            // Git has answered: not knowing where it leads takes nothing from
            // that. It is then taken for the main checkout, as it was kept.
            // An older git's list has a path only up to a line break in it.
            let leads_to = physical(runner, repo).ok();
            Some(MovedMain {
                kept: repo.to_owned(),
                path: main.to_owned(),
                leads_elsewhere: leads_to.is_some_and(|real| real.split(end).next() != Some(main)),
            })
        }
        None => None,
    };
    Ok(HostListing { asked, answered, worktrees, unsure, moved, linked: Vec::new() })
}

/// Prints where each of the paths leads, as [`PHYSICAL_SCRIPT`] names it, each
/// with a line end and then a NUL. Nothing before the NUL for one that leads
/// nowhere, or that may not be looked into.
const WHERE_SCRIPT: &str = "\
for kept; do
  there=$(cd -P -- \"$kept\" 2>/dev/null && pwd -P && echo .)
  printf '%s\\0' \"${there%.}\"
done";

/// Where each of `folders` leads.
fn links_of(runner: &dyn HostRunner, folders: &[&str]) -> Result<Vec<LinkedFolder>, String> {
    if folders.is_empty() {
        return Ok(Vec::new());
    }
    let mut ask = vec!["/bin/sh", "-c", WHERE_SCRIPT, "_"];
    ask.extend(folders);
    let out = runner.run(&ask, None, QUICK).map_err(|error| without_secrets(&error))?;
    match out.code {
        Some(0) => {}
        Some(_) => return Err(out.reason()),
        None => return Err("Finding out where the folders lead took too long".to_owned()),
    }
    // A name that is not text is another path here, which is no worktree's. It
    // must not keep the others from being found.
    let there: Vec<&str> = out.stdout.split_terminator('\0').map(printed_path).collect();
    if out.truncated || there.len() != folders.len() {
        return Err("The host did not say where each folder leads".to_owned());
    }
    let links = folders.iter().zip(there).map(|(kept, there)| LinkedFolder {
        kept: (*kept).to_owned(),
        path: Some(there).filter(|there| !there.is_empty()).map(str::to_owned),
    });
    Ok(links.collect())
}

/// Find out which of the `folders` kept on a machine lead to a worktree that
/// git lists by another path, as when a folder above it was moved and a link
/// left in its place. Each listing is given with the path its repository is
/// kept under. The machine is only asked when a worktree is missing, or one is
/// listed that is not kept. When it cannot say, the listings are as they were.
pub fn note_links(
    runner: &dyn HostRunner,
    folders: &[HostFolder],
    listings: &mut [(&str, &mut HostListing)],
) {
    let is_repo = |path: &str| listings.iter().any(|(repo, _)| *repo == path);
    let others: Vec<&HostFolder> = folders
        .iter()
        .filter(|folder| !folder.is_main_checkout() && !is_repo(&folder.path))
        .collect();
    let is_missing = |folder: &HostFolder| {
        let is_there = |listing: &HostListing| {
            lists(listing, &folder.path) || is_unsure(listing, &folder.path)
        };
        folder.repo.is_some() && !listings.iter().any(|(_, listing)| is_there(listing))
    };
    let is_new = |listing: &HostListing| {
        let main = listing.moved.as_ref().map(|moved| moved.path.as_str());
        let mut others = listing.worktrees.iter().filter(|one| Some(one.path.as_str()) != main);
        others.any(|one| !folders.iter().any(|folder| folder.path == one.path))
    };
    let is_wanted = others.iter().any(|folder| is_missing(folder))
        || listings.iter().any(|(_, listing)| is_new(listing));
    if is_wanted {
        // Also those that git lists: it can have an old record of one by the path
        // it had before the folder above was moved.
        let others: Vec<&str> = others.iter().map(|folder| folder.path.as_str()).collect();
        // Not knowing takes nothing from what git answered: one that is missing
        // is asked about again before anything is closed.
        if let Ok(links) = links_of(runner, &others) {
            for (_, listing) in listings {
                listing.linked.clone_from(&links);
            }
        }
    }
}

/// The worktree in a listing that is at `path`, or that `path` leads to through
/// a link. None as well when the machine cannot say where it leads.
pub fn listed_at<'a>(
    runner: &dyn HostRunner,
    listing: &'a HostListing,
    path: &str,
) -> Option<&'a ListedHostWorktree> {
    let find = |path: &str| listing.worktrees.iter().find(|worktree| worktree.path == path);
    find(path).or_else(|| find(&physical(runner, path).ok()?))
}

/// What a repository has at a path ([`worktree_at`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FoundAt {
    Worktree(ListedHostWorktree),
    Nothing,
    /// The machine did not say in time whose the worktree there is.
    Unsure,
}

/// The worktree of `repo` that is at `path` now, or that `path` leads to. Ask
/// this before the user is asked about deleting it, and delete that one: the link
/// can lead to another by then.
pub fn worktree_at(runner: &dyn HostRunner, repo: &str, path: &str) -> Result<FoundAt, String> {
    let mut listed = list_worktrees(runner, repo)?;
    if !listed.unsure.is_empty() {
        let real = match is_unsure(&listed, path) || lists(&listed, path) {
            true => Ok(path.to_owned()),
            false => physical(runner, path),
        };
        let is_told = match real {
            Ok(real) => ask_whose(runner, repo, &mut listed, &real).is_ok(),
            Err(_) => is_there(runner, path)? == Some(false),
        };
        if !is_told {
            return Ok(FoundAt::Unsure);
        }
    }
    let found = listed_at(runner, &listed, path).cloned();
    Ok(found.map_or(FoundAt::Nothing, FoundAt::Worktree))
}

/// Whether a folder is there: 0 if so, 1 if not, and 2 when that cannot be
/// told, as when a folder above it, or above what it links to, may not be
/// looked into. The `/.` has `ls` follow a link.
const IS_THERE_SCRIPT: &str = "\
[ -d \"$1\" ] && exit 0
said=$(LC_ALL=C ls -d -- \"$1/.\" 2>&1) && exit 0
case $said in *': No such file or directory' | *': Not a directory') exit 1 ;; esac
exit 2";

/// Whether the machine says that neither a worktree's folder nor its repository is
/// there. Not the folder alone: it can be on a disk that is not connected, and git
/// not have answered for another reason.
pub fn is_gone_with_repo(runner: &dyn HostRunner, repo: &str, folder: &str) -> bool {
    [folder, repo].iter().all(|path| is_there(runner, path) == Ok(Some(false)))
}

/// The path git has for a fan-out contestant's worktree at `folder`: the one that
/// `repo`, which it was made from, has there on its `branch`. `Ok(None)` when it is
/// gone or something else is there, `Err` when the machine could not tell.
pub fn contestant_at(
    runner: &dyn HostRunner,
    repo: &str,
    branch: &str,
    folder: &str,
) -> Result<Option<String>, String> {
    match worktree_at(runner, repo, folder) {
        Ok(FoundAt::Worktree(found)) => {
            Ok((found.branch.as_deref() == Some(branch)).then_some(found.path))
        }
        Ok(FoundAt::Nothing) => Ok(None),
        // One from before can have the clone's sign-in in its own path.
        Ok(FoundAt::Unsure) => Err(without_sign_ins_of_path(repo, &not_told(folder))),
        // Its repository can be gone too, and then lists nothing.
        Err(_) if is_gone_with_repo(runner, repo, folder) => Ok(None),
        Err(error) => Err(without_sign_ins_of_path(repo, &error)),
    }
}

/// [`contestant_at`] for the one to keep, which has to be there: git goes on listing
/// a locked worktree without its folder, or with another folder in its place.
pub fn kept_contestant_at(
    runner: &dyn HostRunner,
    repo: &str,
    branch: &str,
    folder: &str,
) -> Result<Option<String>, String> {
    let Some(found) = contestant_at(runner, repo, branch, folder)? else {
        return Ok(None);
    };
    if is_there(runner, &found)? == Some(false) {
        return Ok(None);
    }
    let look = ["/bin/sh", "-c", "[ -d \"$1\" ] || exit 2; [ -e \"$1/.git\" ]", "_", &found];
    match runner.run(&look, None, QUICK)?.code {
        Some(0) => {}
        Some(1) => return Ok(None),
        _ => return Err(without_sign_ins_of_path(repo, &not_told(folder))),
    }
    // By git there, not by the record alone: a `.git` can be left that is no use.
    let head = git_ok(runner, &found, &["symbolic-ref", "HEAD"], QUICK)
        .map_err(|error| without_sign_ins_of_path(repo, &error))?;
    // In full: the short name is another when a tag is called the same.
    Ok((head.trim().strip_prefix("refs/heads/") == Some(branch)).then_some(found))
}

/// Whether a folder is there; none when the machine cannot tell. Ask before a
/// program is run in one that may be gone: that it could not be started there
/// reads as the machine not answering.
pub fn is_there(runner: &dyn HostRunner, folder: &str) -> Result<Option<bool>, String> {
    let look = ["/bin/sh", "-c", IS_THERE_SCRIPT, "_", folder];
    Ok(match runner.run(&look, None, QUICK)?.code {
        Some(0) => Some(true),
        Some(1) => Some(false),
        _ => None,
    })
}

/// What a machine says of worktrees that a listing of their repository lacked, or
/// that the listing of another one has too.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedAgain {
    /// Just before the machine was asked what is at their paths.
    pub asked: Instant,
    /// The other repositories that have a worktree at such a path now, and what
    /// git lists for them, without those of the paths that are not theirs. `main`
    /// is the path that one is kept under, if it is.
    pub others: Vec<(RepoProbe, HostListing)>,
    /// The paths where there is a worktree now that cannot be shown with its
    /// repository: that one is bare, or in a folder apart from its checkout, or
    /// at a path it cannot be kept by, or the path leads to a main checkout
    /// through a link.
    pub plain: Vec<String>,
    /// The paths of which the machine could not tell what is there.
    pub unsure: Vec<String>,
    /// What git lists for their own repository, asked after all of these. It
    /// tells which of the paths lead to one of its worktrees through a link. None
    /// when it could not say, as when that one is gone: then nothing tells that
    /// those which are not in `others` or `plain` are.
    pub listed: Option<HostListing>,
}

/// What is where a worktree of a repository was.
enum NowThere {
    /// A worktree of another one.
    Of(Box<(RepoProbe, HostListing)>),
    /// A worktree that cannot be shown with its repository.
    Plain,
    /// None of those. Whether there is one of the same repository, its own
    /// listing says.
    NoOther,
}

/// Run in a worktree: whether it is the one that git keeps for its `.git` file,
/// which names a folder of the repository that in turn names the worktree. 1 for
/// a copy of its folder, whose file is the same, and 2 when that cannot be told,
/// as when the folder it names may not be looked into. A main checkout, whose
/// `.git` is the repository's own, has no such record: git gives both of its
/// folders as `.git`, and a worktree's in full. (It is not asked for full paths,
/// which one before 2.31 cannot give.) As git does, this leaves out spaces and
/// line ends after the path. The `.` keeps the line breaks that a folder's name
/// ends in.
const IS_OWN_SCRIPT: &str = "\
here=$(pwd -P && echo .) && kept=$(git rev-parse --git-dir) || exit 2
common=$(git rev-parse --git-common-dir) || exit 2
[ \"$kept\" != \"$common\" ] && [ -e \"$kept/gitdir\" ] || exit 0
own=$(cat -- \"$kept/gitdir\") && cd -- \"$kept\" || exit 2
own=${own%\"${own##*[![:space:]]}\"}
own=${own%/.git}
cd -P -- \"$own\" 2>/dev/null || {
  case $(LC_ALL=C ls -d -- \"$own/.\" 2>&1) in
    *': No such file or directory' | *': Not a directory') exit 1 ;;
  esac
  exit 2
}
own=$(pwd -P && echo .) || exit 2
[ \"$own\" = \"$here\" ] || exit 1";

/// Ask git once more for the worktrees of `repo`, some of which, at `paths`,
/// were not in a listing, or were in that of another repository. Another can have been made at such a path from
/// another repository, which the listings of `repo` do not tell, so each path is
/// asked about too. `kept` are the paths that the machine's repositories are
/// kept under.
pub fn list_again(
    runner: &dyn HostRunner,
    repo: &str,
    paths: &[String],
    kept: &[String],
) -> Result<ListedAgain, String> {
    let asked = Instant::now();
    let mut others: Vec<(RepoProbe, HostListing)> = Vec::new();
    let (mut plain, mut unsure, mut owned) = (Vec::new(), Vec::new(), Vec::new());
    for path in paths {
        match now_there(runner, repo, path, paths, kept) {
            Ok(NowThere::Of(found)) => {
                let (probe, listing) = *found;
                owned.push((path, probe.main.clone()));
                // The newest of each.
                others.retain(|(there, _)| there.main != probe.main);
                others.push((probe, listing));
            }
            Ok(NowThere::Plain) => plain.push(path.clone()),
            Ok(NowThere::NoOther) => {}
            Err(_) => unsure.push(path.clone()),
        }
    }
    // Git goes on listing a locked worktree whose folder is gone, or is a copy of
    // another's now.
    for (there, listing) in &mut others {
        let is_theirs =
            |at: &str| owned.iter().any(|(path, main)| path.as_str() == at && *main == there.main);
        let links = &listing.linked;
        listing.worktrees.retain(|worktree| {
            let leading = links.iter().filter(|link| link.path.as_ref() == Some(&worktree.path));
            let leading = leading.map(|link| &link.kept);
            let mut at = leading.chain(paths.iter().filter(|path| **path == worktree.path));
            let first = at.next();
            first.is_none_or(|first| is_theirs(first) || at.any(|path| is_theirs(path)))
        });
    }
    let there: Vec<&str> = paths.iter().map(String::as_str).collect();
    // What is not listed after this is closed, so not knowing where the paths
    // lead is no answer.
    let own = list_worktrees(runner, repo)
        .and_then(|listed| Ok(HostListing { linked: links_of(runner, &there)?, ..listed }));
    let listed = match own {
        Ok(listed) => Some(listed),
        Err(error) if others.is_empty() && plain.is_empty() => return Err(error),
        Err(_) => None,
    };
    Ok(ListedAgain { asked, others, plain, unsure, listed })
}

/// What is said of a worktree in [`HostListing::unsure`].
pub fn not_told(path: &str) -> String {
    format!("The host did not say in time whose worktree {} is", shown_host_path(path))
}

fn is_unsure(listing: &HostListing, path: &str) -> bool {
    listing.unsure.iter().any(|worktree| worktree.path == path)
}

fn lists(listing: &HostListing, path: &str) -> bool {
    listing.worktrees.iter().any(|worktree| worktree.path == path)
}

fn now_there(
    runner: &dyn HostRunner,
    repo: &str,
    path: &str,
    paths: &[String],
    kept: &[String],
) -> Result<NowThere, String> {
    if !is_there(runner, path)?.ok_or("The host could not say whether it is there")? {
        return Ok(NowThere::NoOther);
    }
    let Some(Top { toplevel, main }) = read_top(runner, path)? else {
        return Ok(NowThere::NoOther);
    };
    // A folder inside another working copy is not one itself.
    if !leads_to(runner, path, &toplevel)? {
        return Ok(NowThere::NoOther);
    }
    match runner.run(&["/bin/sh", "-c", IS_OWN_SCRIPT], Some(path), QUICK)?.code {
        Some(0) => {}
        Some(1) => return Ok(NowThere::NoOther),
        _ => return Err("The host could not say whose worktree it is".to_owned()),
    }
    // A link to a main checkout: that one is kept by its repository's path.
    let is_linked_main = toplevel != path && main.as_deref() == Some(toplevel.as_str());
    let main = main.map(|main| kept_main(runner, kept, &main)).transpose()?;
    if main.as_deref() == Some(repo) {
        return Ok(NowThere::NoOther);
    }
    // One without a main checkout is asked from here.
    let mut listing = list_worktrees(runner, main.as_deref().unwrap_or(path))?;
    if !lists(&listing, &toplevel) {
        if is_unsure(&listing, &toplevel) {
            return Err(not_told(path));
        }
        // Git lists a clone whose repository is in a folder of its own
        // (`--separate-git-dir`) by that folder. It is there all the same, unless
        // it was deleted since.
        return match is_there(runner, path)? {
            Some(true) => Ok(NowThere::Plain),
            Some(false) => Ok(NowThere::NoOther),
            None => Err("The host could not say whether it is there".to_owned()),
        };
    }
    Ok(match main {
        Some(main) if !is_linked_main && fits_host_path(&main) => {
            // Of all the paths: this can be the listing used for each of them.
            let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
            listing.linked = links_of(runner, &paths)?;
            // Not asked at the path: a worktree can have a remote of its own.
            let origin = remote_of_clone(runner, &main)?;
            NowThere::Of(Box::new((RepoProbe { main, toplevel, origin }, listing)))
        }
        _ => NowThere::Plain,
    })
}

/// Batched script that prints `<index>\t<created_ms>\t<last_modified_ms>` for
/// each worktree directory passed as a positional argument (`"$@"`). Uses
/// `python3` when available (bounded 256 KiB `git status` prefix, up to 256
/// dirty paths, rename parent directories, and sub-second timestamps) and falls
/// back to POSIX `stat` + `git log` otherwise.
const WORKTREE_TIMESTAMPS_SCRIPT: &str = r#"if command -v python3 >/dev/null 2>&1; then
exec python3 - "$@" <<'PY'
import os, subprocess, sys

MAX_BYTES = 256 * 1024
MAX_ENTRIES = 256

def lstat_ms(p):
    try:
        return os.lstat(p).st_mtime_ns // 1_000_000
    except OSError:
        return None

def stat_ms(p):
    try:
        return os.stat(p).st_mtime_ns // 1_000_000
    except OSError:
        return None

def created_ms(d):
    try:
        st = os.stat(d)
        bt = getattr(st, "st_birthtime", None)
        if bt is not None and bt > 0:
            return int(bt * 1000)
    except OSError:
        return None
    try:
        r = subprocess.run(["stat", "-c", "%W", "--", d], capture_output=True, text=True, timeout=5)
        if r.returncode == 0:
            s = r.stdout.strip()
            if s.isdigit() and int(s) > 0:
                return int(s) * 1000
    except Exception:
        pass
    return None

def max_opt(a, b):
    if a is None:
        return b
    if b is None:
        return a
    return a if a >= b else b

for idx, d in enumerate(sys.argv[1:]):
    if not os.path.isdir(d):
        continue
    c = created_ms(d)
    m = stat_ms(d)
    try:
        r = subprocess.run(
            ["git", "-c", "color.ui=never", "-C", d, "log", "-1", "--no-show-signature", "--format=%ct", "HEAD"],
            capture_output=True, text=True, timeout=5,
        )
        if r.returncode == 0:
            s = r.stdout.strip()
            if s and (s.isdigit() or (s[0] == "-" and s[1:].isdigit())):
                m = max_opt(m, int(s) * 1000)
    except Exception:
        pass
    try:
        proc = subprocess.Popen(
            ["git", "-c", "color.ui=never", "--no-optional-locks", "-C", d, "status", "--porcelain=v1", "-z", "--untracked-files=all"],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        )
        raw = proc.stdout.read(MAX_BYTES + 1) if proc.stdout else b""
        truncated = len(raw) > MAX_BYTES
        if truncated:
            proc.kill()
            raw = raw[:MAX_BYTES]
            end = raw.rfind(b"\0")
            raw = raw[:end + 1] if end >= 0 else b""
        proc.wait(timeout=5)
        if truncated or proc.returncode == 0:
            parts = raw.split(b"\0")
            i = 0
            checked = 0
            n = len(parts)
            while i < n and checked < MAX_ENTRIES:
                entry = parts[i]
                i += 1
                if len(entry) < 4 or entry[2:3] != b" ":
                    continue
                x, y = entry[0:1], entry[1:2]
                rel = entry[3:]
                is_rc = x in (b"R", b"C") or y in (b"R", b"C")
                orig = None
                if is_rc and i < n:
                    orig = parts[i]
                    i += 1
                if not rel:
                    continue
                checked += 1
                full = os.path.join(os.fsencode(d), rel)
                t = lstat_ms(full)
                if t is None:
                    t = stat_ms(os.path.dirname(full))
                m = max_opt(m, t)
                if is_rc:
                    m = max_opt(m, stat_ms(os.path.dirname(full)))
                    if orig:
                        m = max_opt(m, stat_ms(os.path.dirname(os.path.join(os.fsencode(d), orig))))
    except Exception:
        pass
    print(f"{idx}\t{'' if c is None else c}\t{'' if m is None else m}")
PY
fi
idx=0
for d in "$@"; do
    if [ -d "$d" ]; then
        c=""
        bt=$(stat -c '%W' -- "$d" 2>/dev/null || stat -f '%B' -- "$d" 2>/dev/null || true)
        case "$bt" in
            ''|0|*[!0-9]*) ;;
            *) c="${bt}000" ;;
        esac
        m=""
        dm=$(stat -c '%Y' -- "$d" 2>/dev/null || stat -f '%m' -- "$d" 2>/dev/null || true)
        case "$dm" in
            ''|*[!0-9]*) dm="" ;;
        esac
        ct=$(git -c color.ui=never -C "$d" log -1 --no-show-signature --format=%ct HEAD 2>/dev/null || true)
        case "$ct" in
            ''|*[!0-9]*) ct="" ;;
        esac
        if [ -n "$dm" ] && [ -n "$ct" ]; then
            if [ "$dm" -ge "$ct" ]; then m="${dm}000"; else m="${ct}000"; fi
        elif [ -n "$dm" ]; then
            m="${dm}000"
        elif [ -n "$ct" ]; then
            m="${ct}000"
        fi
        printf '%s\t%s\t%s\n' "$idx" "$c" "$m"
    fi
    idx=$((idx + 1))
done"#;

/// Fetch `(dir, created_at_ms, last_modified_at_ms)` for a batch of worktree
/// directories on a host in a single round-trip. Unreachable or unreadable
/// directories are omitted cleanly.
pub fn worktree_timestamps(
    runner: &dyn HostRunner,
    dirs: &[&str],
) -> Vec<(String, Option<i64>, Option<i64>)> {
    if dirs.is_empty() {
        return Vec::new();
    }
    let mut argv: Vec<&str> = Vec::with_capacity(dirs.len() + 3);
    argv.extend(["sh", "-c", WORKTREE_TIMESTAMPS_SCRIPT, "tempest-timestamps"]);
    argv.extend_from_slice(dirs);
    let Ok(out) = runner.run(&argv, None, QUICK) else {
        return Vec::new();
    };
    if !out.succeeded() {
        return Vec::new();
    }
    let mut results = Vec::new();
    for line in out.stdout.lines() {
        let mut fields = line.split('\t');
        let Some(idx) = fields.next().and_then(|s| s.trim().parse::<usize>().ok()) else {
            continue;
        };
        let Some(&dir) = dirs.get(idx) else {
            continue;
        };
        let created = fields.next().and_then(|s| s.trim().parse::<i64>().ok());
        let modified = fields.next().and_then(|s| s.trim().parse::<i64>().ok());
        results.push((dir.to_owned(), created, modified));
    }
    results
}

/// The account's home directory on the machine.
pub fn home_dir(runner: &dyn HostRunner) -> Result<String, String> {
    let out = runner.run(&["/bin/sh", "-c", "printf %s \"$HOME\""], None, QUICK)?;
    if out.succeeded() {
        out.require_complete_utf8("home_dir")?;
    }
    let home = whole_drive(out.stdout.trim_end_matches('/'));
    if out.succeeded() && is_full_path_there(&home) {
        Ok(home)
    } else {
        Err("The machine did not say where its home directory is".to_owned())
    }
}

/// Where a worktree called `name` goes on a machine: beside the others of
/// its repository under `~/tempest/worktrees`, as on this Mac.
pub fn worktree_dest(home: &str, repo_path: &str, name: &str) -> String {
    // A repository at the top of a drive (`C:/app`) has the drive in its slug,
    // and no folder can be called that there.
    let slug = repo_slug(&without_sign_in_parts(repo_path));
    let slug = if is_drive_path(repo_path) { slug.replace(':', "") } else { slug };
    join_remote_path(&join_remote_path(&join_remote_path(home, "tempest/worktrees"), &slug), name)
}

/// The clone kept on `machine` to use for the repository at `local_repo` here,
/// whose remote is `origin`: the first of [`HostFolders::repos_for`]. One that is
/// there only for an id from before capitals counted is asked for its remote, and
/// passed over when that is another. `Err` when that could not be told.
pub fn clone_to_use<'a>(
    runner: &dyn HostRunner,
    folders: &'a HostFolders,
    machine: &str,
    local_repo: &str,
    origin: Option<&str>,
) -> Result<Option<&'a HostRepo>, String> {
    let id = origin.and_then(RemoteId::of);
    for clone in folders.repos_for(machine, local_repo, origin) {
        let is_certain = clone.local_repo.as_deref() == Some(local_repo) || clone.origin == id;
        // What to do about one that is gone is for the caller to say.
        if is_certain || is_free(runner, &clone.path)? {
            return Ok(Some(clone));
        }
        let now = remote_of_clone(runner, &clone.path)?;
        if now.as_deref().zip(origin).is_some_and(|(now, ours)| same_remote(now, ours)) {
            return Ok(Some(clone));
        }
    }
    Ok(None)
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
/// folder they are in ([`repo_slug`]), so that one has to stay the same.
fn without_sign_in_parts(repo_path: &str) -> String {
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

/// Where Tempest clones a repository it was not shown a checkout of.
pub fn clone_dest(home: &str, name: &str) -> String {
    join_remote_path(&join_remote_path(home, "tempest/repos"), name)
}

/// The directory name for a clone of `url`: the last part of its path. None for
/// one that asks for something (`?…`), which can hold a token: it is not cloned.
pub fn clone_name(url: &str) -> Option<String> {
    let normalized = normalize_remote_url(url)?;
    let is_web = url.split_once("://").is_some_and(|(scheme, _)| !is_over_ssh(scheme));
    if is_web && without_sign_in(url).contains('?') {
        return None;
    }
    let name = normalized.rsplit('/').next()?.to_owned();
    is_valid_worktree_name(&name.replace('.', "-")).then_some(name)
}

/// How a clone on the machine came to be there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cloned {
    /// Made now.
    New,
    /// One was already at the place, of the same remote.
    Found,
}

/// `0` there and a directory, `1` not there, `2` there and something else.
const DEST_STATE_SCRIPT: &str = "\
if [ -d \"$1\" ]; then exit 0; fi
if [ -e \"$1\" ] || [ -L \"$1\" ]; then exit 2; fi
exit 1";

/// Whether nothing is at `dest` on the machine, so that a worktree can be made
/// there.
pub fn is_free(runner: &dyn HostRunner, dest: &str) -> Result<bool, String> {
    let ask = ["/bin/sh", "-c", DEST_STATE_SCRIPT, "_", dest];
    let out =
        runner.run(&ask, None, QUICK).map_err(|error| redact_host_path_error(dest, &error))?;
    match out.code {
        Some(1) => Ok(true),
        Some(0 | 2) => Ok(false),
        _ => Err(format!(
            "The host could not say whether there is something at {}",
            shown_host_path(dest)
        )),
    }
}

/// Have a clone of `url` at `dest` on the machine, cloning with the
/// machine's own git and access if there is none: a sign-in in the address
/// is not passed on. A token in its path is, so ask first where there may be
/// one ([`may_hold_token`]). Neither is shown in what is said about it. A
/// directory already there is used only if it is the main checkout of a clone
/// of the same remote; anything else is left alone and reported.
pub fn ensure_clone(runner: &dyn HostRunner, url: &str, dest: &str) -> Result<Cloned, String> {
    if url.starts_with('-') || !is_full_path_there(dest) {
        return Err("That is not a remote's address".to_owned());
    }
    let given = url;
    let url = without_sign_in(given);
    let url = url.as_str();
    let shown = shown_address(url);
    let state = runner.run(&["/bin/sh", "-c", DEST_STATE_SCRIPT, "_", dest], None, QUICK)?;
    match state.code {
        Some(0) => {
            let same = probe_repo(runner, dest)?.is_some_and(|probe| {
                probe.origin.as_deref().is_some_and(|origin| same_remote(origin, url))
                    && leads_to(runner, dest, &probe.main) == Ok(true)
            });
            if same {
                Ok(Cloned::Found)
            } else {
                Err(format!("{dest} is already there, and is not a clone of {shown}"))
            }
        }
        Some(1) => {
            let parent = dest.rsplit_once('/').map_or("/", |(parent, _)| parent);
            let parent = if parent.is_empty() { "/" } else { parent };
            let made = runner.run(&["mkdir", "-p", "--", parent], None, QUICK)?;
            if !made.succeeded() {
                return Err(made.reason());
            }
            let clone = ["git", "clone", "--", url, dest];
            // What kept it from being run at all can name the address too.
            let out = runner.run(&clone, Some(parent), NETWORK).map_err(|error| {
                let redacted = without_secrets_in_output_with_surviving(&error);
                let mut bases: Vec<(&str, &[bool])> = vec![(&error, &redacted.raw_surviving)];
                if let Some((ref unesc, ref surv)) = redacted.unescaped {
                    bases.push((unesc.as_str(), surv.as_slice()));
                }
                without_these_with_raw(
                    &token_parts(url),
                    &secret_values(url),
                    &redacted.clean,
                    &bases,
                )
            })?;
            if out.succeeded() {
                Ok(Cloned::New)
            } else {
                // The machine's own settings can have sent git elsewhere.
                let reason = failed_with(runner, parent, Source::Address(url), &out);
                let own_access = if url == given {
                    ""
                } else {
                    "\nThe sign-in in this repository's remote address is not sent to other machines. That one needs access of its own."
                };
                Err(if out.code.is_none() {
                    format!(
                        "Cloning {shown} took more than ten minutes and was stopped. Clone it on that machine by hand, then add its folder."
                    )
                } else if reason.is_empty() {
                    format!("Cloning {shown} did not finish{own_access}")
                } else {
                    format!("Cloning {shown} failed:\n{reason}{own_access}")
                })
            }
        }
        _ => Err(format!("{dest} is already there, and is not a directory")),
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
    out: &mut Vec<std::ops::Range<usize>>,
    delim_rewrites: &mut Vec<(std::ops::Range<usize>, char)>,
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
fn redact_host_path_segments(path: &str) -> String {
    let mut before = "";
    let mut out = String::with_capacity(path.len());
    let mut pending_sep = "";
    let split_backslash = uses_backslash_separators(path);
    for (whole, sep) in split_path_segments(path, split_backslash) {
        let query = query_of_part(whole);
        let part = &whole[..whole.len() - query.map_or(0, str::len)];
        let sign_in = sign_in_of_part(before, part);
        before = if part.is_empty() { before } else { part };
        if whole.is_empty() || !part.is_empty() {
            out.push_str(pending_sep);
            if !part.is_empty() {
                let redacted_part = without_secrets_in_plain_path(part);
                let has_non_addr = redacted_part != part;
                let cleaned = match (sign_in, has_non_addr) {
                    (Some(_), true) => "…".to_owned(),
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

/// A folder on a host, to be shown in a notice or timeout error: on one line,
/// without secrets in any address (including single-slash or escaped forms, and
/// across escape sequences), without non-address secrets (even under long
/// parent directories or after backslashes), and without scheme-less sign-in or
/// query path parts.
fn shown_host_path(path: &str) -> String {
    let hide = |text: &str| {
        let text = cut_at_sign_in_with_secret(text);
        redact_host_path_segments(&without_secrets_in_plain_path(&text))
    };
    let shown = hide(&one_line(&hide(path)));
    let starts_sequence = |c: char| c == '\x1b' || ('\u{80}'..='\u{9f}').contains(&c);
    match first_address_prefix_end(&shown) {
        Some(end) if path.contains(starts_sequence) => format!("{}…", &shown[..end]),
        _ => shown,
    }
}

/// Redact secrets from an error returned while inspecting `path` on a host,
/// including JSON-escaped or escape-split addresses and any secret carried
/// inside `path` itself (whether echoed verbatim, with links resolved,
/// JSON-escaped, repeated bare, or after control-character stripping).
fn redact_host_path_error(path: &str, error: &str) -> String {
    let secrets = extract_path_secrets(path);
    let mut all_known = secrets.known_values;
    for val in without_secrets_in_output_collecting(error).1.as_extra_list() {
        if !all_known.iter().any(|existing| existing == &val) {
            all_known.push(val);
        }
    }
    let shown = shown_host_path(path);
    let one = one_line(path);
    let hide_path = |text: &str| {
        let mut out = if !path.trim().is_empty() && shown != path {
            text.replace(path, &shown)
        } else {
            text.to_owned()
        };
        if !one.is_empty() && one != path && one != shown {
            out = out.replace(&one, &shown);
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
    for span in &secrets.delim_spans {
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
    clean = hide_path(&clean);
    for span in &secrets.delim_spans {
        clean = replace_escape_aware(&clean, span.as_str(), span.replacement());
    }
    for (span, replacement) in &secrets.seg_spans {
        clean = replace_escape_aware(&clean, span, replacement);
    }
    clean
}

fn physical(runner: &dyn HostRunner, dir: &str) -> Result<String, String> {
    let out = runner.run(&["/bin/sh", "-c", PHYSICAL_SCRIPT, "_", dir], None, QUICK)?;
    match out.code {
        Some(0) => {}
        Some(_) => return Err(out.reason()),
        None => {
            let dir = shown_host_path(dir);
            return Err(format!("Finding out where {dir} leads took too long"));
        }
    }
    out.require_complete_utf8("pwd -P")?;
    Ok(printed_path(&out.stdout).to_owned())
}

fn ref_exists(runner: &dyn HostRunner, repo: &str, name: &str) -> Result<bool, String> {
    Ok(git(runner, repo, &["show-ref", "--verify", "--quiet", name], QUICK)?.succeeded())
}

/// What a new branch starts from: the remote's default branch as last
/// fetched, so that work begins from what everyone has, or failing a
/// remote whatever the main checkout has out.
pub fn default_base(runner: &dyn HostRunner, repo: &str) -> Result<String, String> {
    let head = git(runner, repo, &["symbolic-ref", "-q", "refs/remotes/origin/HEAD"], QUICK)?;
    if head.succeeded() {
        let target = head.stdout.trim();
        if let Some(short) = target.strip_prefix("refs/remotes/")
            && ref_exists(runner, repo, target)?
        {
            return Ok(short.to_owned());
        }
    }
    for branch in ["main", "master"] {
        if ref_exists(runner, repo, &format!("refs/remotes/origin/{branch}"))? {
            return Ok(format!("origin/{branch}"));
        }
    }
    Ok("HEAD".to_owned())
}

fn is_branch_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.contains("..")
        && !name.chars().any(|c| c.is_control() || " ~^:?*[\\".contains(c))
}

/// What to make.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewHostWorktree<'a> {
    /// The main checkout of the repository, on the machine.
    pub repo: &'a str,
    /// The worktree's name: its directory, and its branch unless one is
    /// given.
    pub name: &'a str,
    /// The branch to have out, when not `name`.
    pub branch: Option<&'a str>,
    /// Whether the branch is one that exists, there or on the remote,
    /// rather than a new one.
    pub use_existing_branch: bool,
    /// The branch a new one starts from, when not the remote's default.
    pub start_from: Option<&'a str>,
}

/// A worktree made on a machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatedHostWorktree {
    /// Absolute path there.
    pub path: String,
    pub branch: String,
    /// What a new branch was started from.
    pub base: Option<String>,
    /// The commit a new branch was started at, by its full name.
    pub commit: Option<String>,
    /// What did not go as hoped, the worktree existing all the same.
    pub warnings: Vec<String>,
}

/// Make a worktree of a repository on a machine, under that account's
/// `~/tempest/worktrees`. The remote is fetched first, so a new branch
/// starts from its default branch as it is now and an existing one can be
/// one only the remote has; a fetch that fails is a warning, not a stop.
pub fn create_worktree(
    runner: &dyn HostRunner,
    new: &NewHostWorktree<'_>,
) -> Result<CreatedHostWorktree, String> {
    create_worktree_in(runner, new, None, |_, _| Ok(()))
}

/// [`create_worktree`], in the repository that `new.repo` was `found` to be.
/// Another can be put at its path meanwhile, as fetching takes a while, so it is
/// looked at again right before the worktree is made. `before_add` runs right
/// before `git worktree add` with the resolved path of the worktree to be made
/// and the commit a new branch starts at (if any).
fn create_worktree_in(
    runner: &dyn HostRunner,
    new: &NewHostWorktree<'_>,
    found: Option<&RepoProbe>,
    mut before_add: impl FnMut(&str, Option<&str>) -> Result<(), String>,
) -> Result<CreatedHostWorktree, String> {
    if !is_valid_worktree_name(new.name) {
        return Err("Name contains invalid characters".to_owned());
    }
    let branch = new.branch.filter(|branch| !branch.is_empty()).unwrap_or(new.name);
    if !is_branch_name(branch) {
        return Err("That is not a branch's name".to_owned());
    }
    let home = home_dir(runner)?;
    let dest = worktree_dest(&home, new.repo, new.name);
    let state = runner.run(&["/bin/sh", "-c", DEST_STATE_SCRIPT, "_", &dest], None, QUICK)?;
    if state.code != Some(1) {
        return Err(format!("There is already something at {dest}"));
    }
    let parent = dest.rsplit_once('/').map_or("/", |(parent, _)| parent);
    let made = runner.run(&["mkdir", "-p", "--", parent], None, QUICK)?;
    if !made.succeeded() {
        return Err(made.reason());
    }
    // As git names it from now on, links resolved (a home behind a link).
    // Asked first: once the worktree is there, the machine may be lost.
    let dest = join_remote_path(&physical(runner, parent)?, new.name);

    let mut warnings = Vec::new();
    let mut fetch_failed = None;
    let has_remote = !git(runner, new.repo, &["remote"], QUICK)?.stdout.trim().is_empty();
    if has_remote {
        let fetched = git(runner, new.repo, &["fetch", "--prune", "origin"], NETWORK)
            .map_err(|error| without_secrets(&error))?;
        if !fetched.succeeded() {
            let failed = failed_with(runner, new.repo, Source::Remote("origin"), &fetched);
            warnings.push(format!(
                "The remote could not be fetched there, so the worktree starts from what that machine already had:\n{failed}"
            ));
            fetch_failed = Some(failed);
        }
    }

    let base = match (new.use_existing_branch, new.start_from) {
        (true, _) => None,
        (false, Some(start)) => Some(base_named(runner, new.repo, start, fetch_failed)?),
        (false, None) => Some(default_base(runner, new.repo)?),
    };
    check_unchanged(runner, new.repo, found)?;
    let commit = match &base {
        Some(base) => {
            let object = if base == "HEAD" {
                "HEAD^{commit}".to_owned()
            } else {
                format!("refs/remotes/{base}^{{commit}}")
            };
            let out = git_ok(
                runner,
                new.repo,
                &["rev-parse", "--verify", "--end-of-options", &object],
                QUICK,
            )?;
            Some(printed_commit(&out)?.to_owned())
        }
        None => None,
    };
    before_add(&dest, commit.as_deref())?;
    let add = match &commit {
        // git makes a local branch that follows the remote's when only
        // the remote has it.
        None => vec!["worktree", "add", "--", &dest, branch],
        Some(commit) => vec!["worktree", "add", "--no-track", "-b", branch, "--", &dest, commit],
    };
    git_ok(runner, new.repo, &add, SLOW)?;
    Ok(CreatedHostWorktree { path: dest, branch: branch.to_owned(), base, commit, warnings })
}

/// What to start a new branch from for one that starts from the remote's
/// `branch`. A branch only the clone has is another worktree's, whatever its
/// name. `create_worktree` has fetched `origin`, or `failed` to, as git said; a
/// remote by another name is fetched here.
fn base_named(
    runner: &dyn HostRunner,
    repo: &str,
    branch: &str,
    mut failed: Option<String>,
) -> Result<String, String> {
    if !is_branch_name(branch) {
        return Err("That is not a branch's name".to_owned());
    }
    if let Some(remote) = tracked_remote(runner, repo)? {
        if remote != "origin" {
            let fetch = ["fetch", "--quiet", "--end-of-options", &remote];
            let fetched = git(runner, repo, &fetch, NETWORK).map_err(|e| without_secrets(&e))?;
            failed = (!fetched.succeeded())
                .then(|| failed_with(runner, repo, Source::Remote(&remote), &fetched));
        }
        if ref_exists(runner, repo, &format!("refs/remotes/{remote}/{branch}"))? {
            return Ok(format!("{remote}/{branch}"));
        }
        // Whether the remote has it is not known then.
        if let Some(failed) = failed {
            return Err(format!(
                "The remote could not be fetched there, and that machine does not have {branch} from before:\n{failed}"
            ));
        }
    }
    Err(format!(
        "The remote has no {branch} to start from. Push it first, or make the worktree on this Mac."
    ))
}

/// Said to an agent that starts in a worktree on a host while its repository
/// is a Jujutsu one here: what it is told, or finds in the repository, can
/// name `jj`.
const GIT_NOT_JJ: &str = "This worktree is on an SSH host, where the repository is a plain Git \
     clone, not a Jujutsu one. Use git here, even where instructions say to use jj.";

/// `prompt` for an agent in a worktree on a host, of a repository kept with
/// `vcs` here. A slash command stays as it is: what follows one is its
/// arguments. One that has the note already gets no second.
pub fn prompt_on_host(vcs: VcsType, prompt: String) -> String {
    // A path has another `/`.
    let first = prompt.split_whitespace().next().unwrap_or_default();
    let is_command = first.strip_prefix('/').is_some_and(|name| !name.contains('/'));
    if vcs == VcsType::Git || is_command || first.is_empty() || prompt.ends_with(GIT_NOT_JJ) {
        return prompt;
    }
    format!("{prompt}\n\n{GIT_NOT_JJ}")
}

/// Whether the clone at `repo` has `commit`, fetching from its remote
/// first when it does not. A commit only this Mac has (not pushed) is
/// not there either way: `Ok(false)`.
pub fn ensure_commit(runner: &dyn HostRunner, repo: &str, commit: &str) -> Result<bool, String> {
    // What kept a command from being run at all can name an address too.
    fetch_commit(runner, repo, commit).map_err(|error| without_secrets(&error))
}

fn fetch_commit(runner: &dyn HostRunner, repo: &str, commit: &str) -> Result<bool, String> {
    if !crate::vcs::is_commit_id(commit) {
        return Err(format!("{commit} is not a commit"));
    }
    let object = format!("{commit}^{{commit}}");
    let has = |runner: &dyn HostRunner| -> Result<bool, String> {
        Ok(git(runner, repo, &["cat-file", "-e", "--end-of-options", &object], QUICK)?.succeeded())
    };
    if has(runner)? {
        return Ok(true);
    }
    // From the remote the repository is matched by (`origin`, or its only
    // remote), as it was when it was linked to this Mac's.
    let Some(remote) = tracked_remote(runner, repo)? else {
        return Ok(false);
    };
    // A fetch that fails leaves the answer at what is there already.
    let _ = git(runner, repo, &["fetch", "--quiet", "--end-of-options", &remote], NETWORK)?;
    has(runner)
}

/// The commit a working copy on a machine has out, by its full name. What else
/// is printed is not repeated: this is saved.
pub fn head_commit(runner: &dyn HostRunner, dir: &str) -> Result<String, String> {
    let head = git_ok(runner, dir, &["rev-parse", "--verify", "HEAD^{commit}"], QUICK)?;
    Ok(printed_commit(&head)?.to_owned())
}

/// The commit `branch` points to in `repo`, by its full name, or `None` when
/// no such local branch exists. `Err` when git could not tell.
pub fn branch_target(
    runner: &dyn HostRunner,
    repo: &str,
    branch: &str,
) -> Result<Option<String>, String> {
    if !is_branch_name(branch) {
        return Ok(None);
    }
    let reference = format!("refs/heads/{branch}");
    let out = git_ok(
        runner,
        repo,
        &["for-each-ref", "--format=%(refname)%00%(objectname)", &reference],
        QUICK,
    )
    .map_err(|error| without_sign_ins_of_path(repo, &error))?;
    let prefix = format!("{reference}\0");
    let Some(rest) = out.strip_prefix(&prefix) else {
        return Ok(None);
    };
    let line = rest.split('\n').next().unwrap_or_default();
    Ok(Some(printed_commit(line)?.to_owned()))
}

/// The short name of the branch checked out in `folder`, or `None` if HEAD is
/// detached. `Err` when git could not tell.
pub fn current_branch(runner: &dyn HostRunner, folder: &str) -> Result<Option<String>, String> {
    // Request the full ref instead of `--short`: when a tag shares the branch's
    // name, `--short` disambiguates as `heads/<branch>`.
    let out = git(runner, folder, &["symbolic-ref", "-q", "HEAD"], QUICK)?;
    match out.code {
        Some(0) => {
            out.require_complete_utf8("git symbolic-ref")?;
            let branch = printed_path(&out.stdout)
                .strip_prefix("refs/heads/")
                .filter(|b| !b.is_empty())
                .map(str::to_owned);
            Ok(branch)
        }
        // 1 means HEAD is detached (not a symbolic ref).
        Some(1) => Ok(None),
        Some(_) => Err(out.reason()),
        None => Err("git symbolic-ref took too long".to_owned()),
    }
}

/// The one commit `git rev-parse` printed, by its full name.
fn printed_commit(printed: &str) -> Result<&str, String> {
    let commit = printed.trim();
    let is_full = crate::vcs::is_commit_id(commit) && matches!(commit.len(), 40 | 64);
    is_full.then_some(commit).ok_or_else(|| "git rev-parse gave no commit".to_owned())
}

/// Whether the repository at `repo` has `commit`, given by its full name, asking
/// no remote for it. `Err` when git could not tell.
pub fn has_commit(runner: &dyn HostRunner, repo: &str, commit: &str) -> Result<bool, String> {
    if !crate::vcs::is_commit_id(commit) {
        return Ok(false);
    }
    let object = format!("{commit}^{{commit}}");
    let ask = ["rev-parse", "--quiet", "--verify", "--end-of-options", &object];
    let out = git(runner, repo, &ask, QUICK)?;
    match out.code {
        // Less than a full name can be a branch's, of any commit.
        Some(0) => {
            out.require_complete_utf8("git rev-parse")?;
            Ok(printed_commit(&out.stdout)?.eq_ignore_ascii_case(commit))
        }
        Some(1) => Ok(false),
        Some(_) => Err(out.reason()),
        None => Err("git rev-parse took too long".to_owned()),
    }
}

/// What a new worktree on a machine may not be called, or be on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TakenNames {
    /// What is in the directory new worktrees are made in.
    pub worktrees: Vec<String>,
    /// The repository's local branches.
    pub branches: Vec<String>,
}

/// The worktree names and branches already taken in the repository whose
/// main checkout is `repo`: what is in the directory its new worktrees
/// are made in ([`worktree_dest`]), and its local branches. A new
/// worktree of one of those names, or on one of those branches, would
/// not be made.
pub fn taken_names(runner: &dyn HostRunner, repo: &str) -> Result<TakenNames, String> {
    let home = home_dir(runner)?;
    let dest = worktree_dest(&home, repo, "x");
    let parent = dest.rsplit_once('/').map_or("/", |(parent, _)| parent);
    let listed = runner.run(
        &["/bin/sh", "-c", "[ -d \"$1\" ] || exit 0; ls -A -- \"$1\"", "_", parent],
        None,
        QUICK,
    )?;
    if !listed.succeeded() {
        return Err(listed.reason());
    }
    listed.require_complete_utf8("ls")?;
    let worktrees = listed.stdout.lines().filter(|n| !n.is_empty()).map(str::to_owned).collect();
    // Full names: a short one is `heads/topic` when a tag `topic` exists.
    let listing = ["for-each-ref", "--format=%(refname)", "refs/heads/"];
    let branches = git_ok(runner, repo, &listing, QUICK)?
        .lines()
        .filter_map(|reference| reference.strip_prefix("refs/heads/"))
        .filter(|b| !b.is_empty())
        .map(str::to_owned)
        .collect();
    Ok(TakenNames { worktrees, branches })
}

/// Stop if `repo` is no longer the main checkout `found` saw earlier.
fn check_unchanged(
    runner: &dyn HostRunner,
    repo: &str,
    found: Option<&RepoProbe>,
) -> Result<(), String> {
    if let Some(found) = found
        && probe_main_checkout(runner, repo)? != *found
    {
        // Neither remote is said: it can have that machine's token in it.
        return Err(format!(
            "{} was replaced or got another remote just now, and may be another project, so no \
             worktree was made in it",
            shown_host_path(repo)
        ));
    }
    Ok(())
}

/// Make a worktree of `repo` on a machine at exactly `commit`, on a new
/// branch: what a fan-out contestant there starts from. The commit must
/// be there already ([`ensure_commit`]).
pub fn create_worktree_at_commit(
    runner: &dyn HostRunner,
    repo: &str,
    name: &str,
    branch: &str,
    commit: &str,
) -> Result<CreatedHostWorktree, String> {
    create_worktree_at_commit_in(runner, repo, None, name, branch, commit)
}

/// Like [`create_worktree_at_commit`], stopping if `repo` is no longer the
/// main checkout `accepted` saw earlier.
pub fn create_worktree_at_commit_checked(
    runner: &dyn HostRunner,
    repo: &str,
    accepted: &RepoProbe,
    name: &str,
    branch: &str,
    commit: &str,
) -> Result<CreatedHostWorktree, String> {
    create_worktree_at_commit_in(runner, repo, Some(accepted), name, branch, commit)
}

fn create_worktree_at_commit_in(
    runner: &dyn HostRunner,
    repo: &str,
    found: Option<&RepoProbe>,
    name: &str,
    branch: &str,
    commit: &str,
) -> Result<CreatedHostWorktree, String> {
    if !is_valid_worktree_name(name) {
        return Err("Name contains invalid characters".to_owned());
    }
    if !is_branch_name(branch) {
        return Err("That is not a branch's name".to_owned());
    }
    if !crate::vcs::is_commit_id(commit) {
        return Err(format!("{commit} is not a commit"));
    }
    let home = home_dir(runner)?;
    let dest = worktree_dest(&home, repo, name);
    let state = runner.run(&["/bin/sh", "-c", DEST_STATE_SCRIPT, "_", &dest], None, QUICK)?;
    if state.code != Some(1) {
        return Err(format!("There is already something at {dest}"));
    }
    check_unchanged(runner, repo, found)?;
    let parent = dest.rsplit_once('/').map_or("/", |(parent, _)| parent);
    let made = runner.run(&["mkdir", "-p", "--", parent], None, QUICK)?;
    if !made.succeeded() {
        return Err(made.reason());
    }
    check_unchanged(runner, repo, found)?;
    let git_repo = found.map_or(repo, |found| found.main.as_str());
    git_ok(
        runner,
        git_repo,
        &["worktree", "add", "--no-track", "-b", branch, "--", &dest, commit],
        SLOW,
    )?;
    let path = physical(runner, &dest).unwrap_or(dest);
    Ok(CreatedHostWorktree {
        path,
        branch: branch.to_owned(),
        base: Some(commit.to_owned()),
        commit: printed_commit(commit).ok().map(str::to_owned),
        warnings: Vec::new(),
    })
}

/// What a working copy on a machine changed since a commit: a fan-out
/// contestant's numbers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChangesSince {
    pub stats: crate::vcs::DiffStats,
    pub changed_files: Vec<String>,
    pub uncommitted: bool,
}

/// Like [`git_ok`], refusing truncated responses while tolerating non-UTF-8
/// filename bytes (`stdout_lossy`) in NUL-delimited Git output so a single
/// non-UTF-8 path does not abort the whole hosted query. Which paths those can
/// be, [`RunOutput::may_be_replaced`] says.
fn git_ok_allow_lossy(
    runner: &dyn HostRunner,
    cwd: &str,
    args: &[&str],
    within: Duration,
) -> Result<RunOutput, String> {
    let out = git(runner, cwd, args, within)?;
    let sub = args.first().copied().unwrap_or_default();
    if out.succeeded() {
        if out.truncated {
            return Err(format!("output from 'git {sub}' on the host was truncated"));
        }
        return Ok(out);
    }
    let reason = out.reason();
    Err(match (out.code, reason.is_empty()) {
        (None, _) => format!("git {sub} took too long"),
        (_, true) => format!("git {sub} failed"),
        (_, false) => reason,
    })
}

/// Counts lines across the relative file paths passed as positional arguments
/// (`"$@"`), skipping symlinks (including symlinked parent directories), binary
/// files (any NUL byte anywhere in the file), empty files, and files larger
/// than 512 KiB. Uses `python3` with kernel `O_NOFOLLOW` descriptor traversal
/// when available, falling back to a single-descriptor `exec 3<` read so each
/// file is read from the exact descriptor that was validated.
const UNTRACKED_LINES_SCRIPT: &str = r#"if command -v python3 >/dev/null 2>&1; then
  exec python3 -c '
import os, stat, sys
total = 0
for rel in sys.argv[1:]:
    parts = [p for p in rel.split("/") if p and p != "."]
    if not parts or any(p == ".." for p in parts):
        continue
    dfd = os.open(".", os.O_RDONLY)
    fd = None
    try:
        for part in parts[:-1]:
            nfd = os.open(part, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0), dir_fd=dfd)
            os.close(dfd)
            dfd = nfd
            if not stat.S_ISDIR(os.fstat(dfd).st_mode):
                os.close(dfd)
                dfd = None
                break
        if dfd is not None:
            fd = os.open(parts[-1], os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0), dir_fd=dfd)
            st = os.fstat(fd)
            if stat.S_ISREG(st.st_mode) and 0 < st.st_size <= 524288:
                chunks = []
                rem = 524289
                while rem > 0:
                    c = os.read(fd, rem)
                    if not c:
                        break
                    chunks.append(c)
                    rem -= len(c)
                data = b"".join(chunks)
                if 0 < len(data) <= 524288 and b"\x00" not in data:
                    total += data.count(b"\n") + (1 if data[-1] != 10 else 0)
    except OSError:
        pass
    finally:
        if fd is not None:
            os.close(fd)
        if dfd is not None:
            os.close(dfd)
print(total)
' "$@"
fi
t=$(mktemp "${TMPDIR:-/tmp}/tempest-cnt.XXXXXX") || exit 1
trap 'rm -f "$t"' EXIT INT TERM
for f do
  d="$f"
  ok=1
  while [ "$d" != "." ] && [ "$d" != "/" ] && [ -n "$d" ]; do
    if [ -L "$d" ]; then ok=0; break; fi
    d=$(dirname -- "$d")
  done
  [ "$ok" = 1 ] && [ ! -L "$f" ] && [ -f "$f" ] || continue
  id1=$(LC_ALL=C ls -id -- "$f" 2>/dev/null) || continue
  exec 3< "$f" 2>/dev/null || continue
  id2=$(LC_ALL=C ls -id -- "$f" 2>/dev/null) || { exec 3<&-; continue; }
  if [ "$id1" != "$id2" ] || [ -L "$f" ] || [ ! -f "$f" ]; then exec 3<&-; continue; fi
  dd bs=524289 count=1 0<&3 > "$t" 2>/dev/null
  exec 3<&-
  s=$(wc -c < "$t" 2>/dev/null) || continue
  [ "$s" -gt 0 ] && [ "$s" -le 524288 ] || continue
  [ "$(tr -d '\000' < "$t" 2>/dev/null | wc -c)" -eq "$s" ] || continue
  n=$(wc -l < "$t" 2>/dev/null) || continue
  e=$(tail -c 1 -- "$t" | wc -l)
  echo $((n + 1 - e))
done | awk '{s+=$1} END {print s+0}'"#;

/// `git check-attr --source "$1"` for the paths in the other arguments, with a git
/// before 2.40, which does not have it: that one is given an index of the commit to
/// read `.gitattributes` from.
const ATTRS_AT_SCRIPT: &str = r#"d=$(mktemp -d "${TMPDIR:-/tmp}/tempest-attr.XXXXXX") || exit 1
trap 'rm -rf "$d"' EXIT
trap 'exit 1' HUP INT TERM
export GIT_INDEX_FILE="$d/index"
git read-tree "$1" || exit 1
shift
git check-attr --cached -z linguist-generated linguist-vendored -- "$@""#;

/// What `.gitattributes` said of `paths` at the commit `base`.
fn linguist_attrs_at(
    runner: &dyn HostRunner,
    worktree: &str,
    base: &str,
    paths: &[&str],
) -> Result<RunOutput, String> {
    let ask =
        ["check-attr", "--source", base, "-z", "linguist-generated", "linguist-vendored", "--"];
    let said = git(runner, worktree, &[&ask, paths].concat(), SLOW)?;
    // An option it does not know.
    if said.code != Some(129) {
        return Ok(said);
    }
    let ask = ["/bin/sh", "-c", ATTRS_AT_SCRIPT, "sh", base];
    runner.run(&[&ask, paths].concat(), Some(worktree), SLOW)
}

/// What the working copy whose top is `worktree` changed since `base`, committed
/// or not, new files included, as the same counts are made for one here. At the
/// top `diff.relative` leaves nothing out, so `--no-relative` is not given: a git
/// before 2.28 refuses it.
pub fn changes_since(
    runner: &dyn HostRunner,
    worktree: &str,
    base: &str,
) -> Result<ChangesSince, String> {
    use crate::vcs::diff_filter::{
        LinguistAttrOverride, parse_linguist_check_attr_z, parse_numstat_z,
        should_include_in_diff_stats,
    };

    if !crate::vcs::is_commit_id(base) {
        return Err(format!("Invalid base commit: {base}"));
    }
    let raw_diff = git_ok_allow_lossy(
        runner,
        worktree,
        &["diff", "--numstat", "-z", "--no-ext-diff", "--submodule=short", "-M", base, "--"],
        SLOW,
    )?;
    let mut tracked_all = std::collections::HashSet::new();
    let _ = parse_numstat_z(raw_diff.stdout.as_bytes(), |path| {
        if !raw_diff.may_be_replaced(path) {
            tracked_all.insert(path.to_owned());
        }
        false
    });

    let untracked = git_ok_allow_lossy(
        runner,
        worktree,
        &["ls-files", "--others", "--exclude-standard", "-z"],
        SLOW,
    )?;
    let untracked_paths: Vec<&str> = untracked
        .stdout
        .split('\0')
        .filter(|p| !p.is_empty() && !untracked.may_be_replaced(p))
        .collect();
    let untracked_set: std::collections::HashSet<&str> = untracked_paths.iter().copied().collect();

    let mut all_files = std::collections::BTreeSet::new();
    for path in &tracked_all {
        all_files.insert(path.clone());
    }
    for path in &untracked_paths {
        all_files.insert((*path).to_owned());
    }

    let mut candidate_paths: Vec<&str> = tracked_all.iter().map(String::as_str).collect();
    candidate_paths.extend(untracked_paths.iter().copied());
    let overrides = if !candidate_paths.is_empty() {
        let mut merged: std::collections::HashMap<String, LinguistAttrOverride> =
            std::collections::HashMap::new();
        for chunk in candidate_paths.chunks(200) {
            let mut args =
                vec!["check-attr", "-z", "linguist-generated", "linguist-vendored", "--"];
            args.extend_from_slice(chunk);
            let attr_out = git_ok(runner, worktree, &args, SLOW)?;
            merged.extend(parse_linguist_check_attr_z(attr_out.as_bytes()));
        }

        // Retired generated files whose `.gitattributes` rule was deleted in the
        // same change are checked against `base`'s `.gitattributes`.
        let deleted_raw = git_ok_allow_lossy(
            runner,
            worktree,
            &[
                "diff",
                "--diff-filter=D",
                "--name-only",
                "-z",
                "--no-ext-diff",
                "--no-renames",
                base,
                "--",
            ],
            SLOW,
        )?;
        let deleted_unspecified: Vec<&str> = deleted_raw
            .stdout
            .split('\0')
            .filter(|p| !p.is_empty() && !deleted_raw.may_be_replaced(p))
            .filter(|p| !untracked_set.contains(p))
            .filter(|p| matches!(merged.get(*p), None | Some(LinguistAttrOverride::Unspecified)))
            .collect();
        for chunk in deleted_unspecified.chunks(200) {
            if let Ok(base_attr) = linguist_attrs_at(runner, worktree, base, chunk)
                && base_attr.succeeded()
            {
                base_attr.require_complete_utf8("git check-attr")?;
                for (path, val) in parse_linguist_check_attr_z(base_attr.stdout.as_bytes()) {
                    merged.entry(path).or_insert(val);
                }
            }
        }
        Some(merged)
    } else {
        None
    };

    let mut kept_tracked = std::collections::HashSet::new();
    let mut stats = parse_numstat_z(raw_diff.stdout.as_bytes(), |path| {
        // The attributes can be those of an untracked file that really has this name.
        let is_told = !raw_diff.may_be_replaced(path);
        let keep = should_include_in_diff_stats(path, overrides.as_ref().filter(|_| is_told));
        if keep && is_told {
            kept_tracked.insert(path.to_owned());
        }
        keep
    });

    let kept_untracked: Vec<&str> = untracked_paths
        .into_iter()
        .filter(|path| should_include_in_diff_stats(path, overrides.as_ref()))
        .collect();
    for path in &kept_untracked {
        if !kept_tracked.contains(*path) {
            stats.files_changed = stats.files_changed.saturating_add(1);
        }
    }
    for chunk in kept_untracked.chunks(200) {
        let mut argv = vec!["/bin/sh", "-c", UNTRACKED_LINES_SCRIPT, "sh"];
        argv.extend_from_slice(chunk);
        let counted = runner.run(&argv, Some(worktree), SLOW)?;
        if !counted.succeeded() {
            let reason = counted.reason();
            return Err(if reason.is_empty() {
                "untracked line count failed on host".to_owned()
            } else {
                reason
            });
        }
        counted.require_complete_utf8("untracked line count")?;
        stats.additions =
            stats.additions.saturating_add(counted.stdout.trim().parse().unwrap_or(0));
    }
    let mut uncommitted = !git_ok_allow_lossy(
        runner,
        worktree,
        &["status", "--porcelain", "--untracked-files=all"],
        SLOW,
    )?
    .stdout
    .trim()
    .is_empty();
    if !uncommitted {
        uncommitted = uncommitted_count(runner, worktree)? > 0;
    }
    Ok(ChangesSince { stats, changed_files: all_files.into_iter().collect(), uncommitted })
}

/// Shared POSIX shell helpers for decoding Git C-quoted paths (`unquote`) and
/// finding tracked files marked `--assume-unchanged` or `--skip-worktree` that
/// exist on disk and differ from the index (`marked_edits`).
///
/// Files left out by a sparse checkout are also marked `S` (`skip-worktree`),
/// do not exist on disk, and are skipped.
const MARKED_EDITS_SH: &str = r#"
nl='
'
tab=$(printf '\t')
unquote() {
  unquoted=$(printf '%s\n' "$1" | LC_ALL=C awk '
    {
      s = $0
      if (length(s) < 2 || substr(s, 1, 1) != "\"" || substr(s, length(s), 1) != "\"") exit 1
      s = substr(s, 2, length(s) - 2)
      out = ""
      i = 1
      n = length(s)
      while (i <= n) {
        c = substr(s, i, 1)
        if (c != "\\") { out = out c; i++; continue }
        if (i == n) { bad = 1; exit 1 }
        e = substr(s, i + 1, 1)
        if (e == "\\") { out = out "\\"; i += 2 }
        else if (e == "\"") { out = out "\""; i += 2 }
        else if (e == "a") { out = out "\a"; i += 2 }
        else if (e == "b") { out = out "\b"; i += 2 }
        else if (e == "f") { out = out "\f"; i += 2 }
        else if (e == "n") { out = out "\n"; i += 2 }
        else if (e == "r") { out = out "\r"; i += 2 }
        else if (e == "t") { out = out "\t"; i += 2 }
        else if (e == "v") { out = out "\v"; i += 2 }
        else if (substr(s, i + 1, 3) ~ /^[0-7][0-7][0-7]$/) {
          v = substr(s, i + 1, 1) * 64 + substr(s, i + 2, 1) * 8 + substr(s, i + 3, 1)
          if (v == 0 || v > 255) { bad = 1; exit 1 }
          out = out sprintf("%c", v)
          i += 4
        } else { bad = 1; exit 1 }
      }
      printf "%s\n.", out
    }
  ') || return 1
  unquoted=${unquoted%"$nl."}
}
exists_in_wt() {
  base=$1; rel=$2
  case $rel in '' | /* | */ | *//* | .. | ../* | */.. | */../* | . | ./* | */. | */./*) return 2 ;; esac
  cur=$base
  rest=$rel
  while :; do
    case $rest in
      */*)
        part=${rest%%/*}
        rest=${rest#*/}
        cur=$cur/$part
        if [ -L "$cur" ] || [ ! -d "$cur" ]; then
          return 1
        fi
        if [ ! -x "$cur" ]; then
          return 2
        fi
        ;;
      *)
        cur=$cur/$rest
        [ -e "$cur" ] || [ -L "$cur" ]
        return $?
        ;;
    esac
  done
}
marked_edits() (
  wt=$1; shift
  raw=$(git -C "$wt" "$@" -c core.quotePath=true ls-files -v -s --full-name --sparse 2>/dev/null)
  rc=$?
  if [ "$rc" -eq 129 ]; then
    raw=$(git -C "$wt" "$@" -c core.quotePath=true ls-files -v -s --full-name) || return 1
  elif [ "$rc" -ne 0 ]; then
    git -C "$wt" "$@" -c core.quotePath=true ls-files -v -s --full-name --sparse >/dev/null
    return "$rc"
  fi
  [ -n "$raw" ] || return 0
  marked=$(printf '%s\n' "$raw" | LC_ALL=C sed -n -e '/^[Sa-z] 040000 /d' -e 's/^[Sa-z] //p')
  [ -n "$marked" ] || return 0
  tmpd=$(mktemp -d "${TMPDIR:-/tmp}/tempest-idx.XXXXXX") || return 1
  trap 'rm -rf -- "$tmpd"' EXIT
  printf '%s\n' "$marked" > "$tmpd/marked" || return 1
  : > "$tmpd/entries" || return 1
  have_any=0
  while IFS= read -r line; do
    [ -n "$line" ] || continue
    case $line in
      *"$tab"*) ;;
      *) return 1 ;;
    esac
    meta=${line%%"$tab"*}
    raw_path=${line#*"$tab"}
    [ -n "$raw_path" ] || return 1
    case $meta in
      [0-7][0-7][0-7][0-7][0-7][0-7]' '[0-9a-f]*' '[0-3]) ;;
      *) return 1 ;;
    esac
    stage=${meta##* }
    if [ "$stage" != 0 ]; then
      printf '%s\n' "$raw_path"
      continue
    fi
    case $raw_path in
      \"*) unquote "$raw_path" || return 1; path=$unquoted ;;
      *) path=$raw_path ;;
    esac
    exists_in_wt "$wt" "$path"
    ex=$?
    if [ "$ex" -eq 0 ]; then
      printf '%s\n' "$line" >> "$tmpd/entries" || return 1
      have_any=1
    elif [ "$ex" -ne 1 ]; then
      return 1
    fi
  done < "$tmpd/marked"
  [ "$have_any" = 1 ] || return 0
  GIT_INDEX_FILE="$tmpd/index" git -C "$wt" "$@" update-index --index-info < "$tmpd/entries" || return 1
  GIT_INDEX_FILE="$tmpd/index" git -C "$wt" "$@" -c core.fsmonitor=false -c core.quotePath=true diff --no-ext-diff --no-textconv --ignore-submodules=none --name-only
)
"#;

/// Run in a worktree: prints the number of uncommitted entries, including edits
/// to tracked files marked `--assume-unchanged` or `--skip-worktree`.
const UNCOMMITTED_COUNT_BODY: &str = r#"
status=$(git -C . -c core.quotePath=true status --porcelain --untracked-files=normal --ignore-submodules=none) || exit
edits=$(marked_edits .) || exit
if [ -z "$edits" ]; then
  if [ -z "$status" ]; then
    echo 0
  else
    printf '%s\n' "$status" | LC_ALL=C awk 'length($0) > 0 { n++ } END { print n + 0 }'
  fi
  exit 0
fi
if [ -z "$status" ]; then
  printf '%s\n' "$edits" | LC_ALL=C awk 'length($0) > 0 { n++ } END { print n + 0 }'
  exit 0
fi
{
  printf '%s\n' "$status" | LC_ALL=C sed 's/^/S/'
  printf '%s\n' "$edits" | LC_ALL=C sed 's/^/E/'
} | LC_ALL=C awk '
  function unq(s,   out, i, n, c, e, v) {
    if (length(s) >= 2 && substr(s, 1, 1) == "\"" && substr(s, length(s), 1) == "\"") {
      s = substr(s, 2, length(s) - 2)
      out = ""
      i = 1
      n = length(s)
      while (i <= n) {
        c = substr(s, i, 1)
        if (c != "\\") { out = out c; i++; continue }
        if (i == n) { bad = 1; exit 1 }
        e = substr(s, i + 1, 1)
        if (e == "\\") { out = out "\\"; i += 2 }
        else if (e == "\"") { out = out "\""; i += 2 }
        else if (e == "a") { out = out "\a"; i += 2 }
        else if (e == "b") { out = out "\b"; i += 2 }
        else if (e == "f") { out = out "\f"; i += 2 }
        else if (e == "n") { out = out "\n"; i += 2 }
        else if (e == "r") { out = out "\r"; i += 2 }
        else if (e == "t") { out = out "\t"; i += 2 }
        else if (e == "v") { out = out "\v"; i += 2 }
        else if (substr(s, i + 1, 3) ~ /^[0-7][0-7][0-7]$/) {
          v = substr(s, i + 1, 1) * 64 + substr(s, i + 2, 1) * 8 + substr(s, i + 3, 1)
          if (v == 0 || v > 255) { bad = 1; exit 1 }
          out = out sprintf("%c", v)
          i += 4
        } else { bad = 1; exit 1 }
      }
      return out
    }
    return s
  }
  length($0) > 1 {
    kind = substr($0, 1, 1)
    body = substr($0, 2)
    if (kind == "S") {
      xy = substr(body, 1, 2)
      rest = substr(body, 4)
      if (substr(xy, 1, 1) == "R" || substr(xy, 1, 1) == "C") {
        if (substr(rest, 1, 1) == "\"") {
          i = 2
          n = length(rest)
          while (i <= n) {
            c = substr(rest, i, 1)
            if (c == "\\") { i += 2; continue }
            if (c == "\"") { break }
            i++
          }
          if (substr(rest, i + 1, 4) == " -> ") rest = substr(rest, i + 5)
        } else {
          p = index(rest, " -> ")
          if (p > 0) rest = substr(rest, p + 4)
        }
      }
      key = unq(rest)
    } else {
      key = unq(body)
    }
    if (length(key) > 0 && !(key in seen)) {
      seen[key] = 1
      count++
    }
  }
  END { if (!bad) print count + 0 }
'
"#;

/// Run in the repository with the path of a worktree: removes it by force, but prints
/// `changed` and keeps it if it has changes ([`uncommitted_count`]). In one go, as a
/// file can be saved between two commands for a host.
const REMOVE_UNCHANGED_BODY: &str = r#"
changes=$(git -C "$1" status --porcelain --untracked-files=normal --ignore-submodules=none) || exit
if [ -n "$changes" ]; then echo changed; exit; fi
edits=$(marked_edits "$1") || exit
if [ -n "$edits" ]; then echo changed; exit; fi
exec git worktree remove --force -- "$1"
"#;

/// How many files in a working copy have changes that are not committed, also
/// those that the settings there leave out of `git status` (including tracked
/// files marked `--assume-unchanged` or `--skip-worktree`).
pub fn uncommitted_count(runner: &dyn HostRunner, worktree: &str) -> Result<usize, String> {
    // Not each file in a folder that is new: there can be more than a host may say.
    let script = format!("{MARKED_EDITS_SH}{UNCOMMITTED_COUNT_BODY}");
    let out = runner.run(&["/bin/sh", "-c", &script], Some(worktree), SLOW)?;
    let text = printed_by("status", out)?;
    text.trim().parse::<usize>().map_err(|_| "Unexpected output from git status".to_owned())
}

/// Run at the top of a worktree with a mode (`all`, `commits` or `uncommitted`):
/// prints `G` and the folder of each repository its submodules have, also of those
/// not checked out just now, and after it `A` and the folder of the one it is or
/// was in, and of it and of each of its own worktrees `H` and the commit it is on,
/// if any, and the scrubbed log of `HEAD` (without author names, emails, URLs,
/// branch names, or commit subjects): `L` and what is in the file, or `R` and what
/// git makes of one that is in no file. `X`, also for the commit, says that this
/// could not be read, or not all of it. `U` says that a submodule or other
/// repository in the worktree has uncommitted changes. Each ends in a NUL, as does
/// the `.` that comes last. `!` stands for what could not be looked at, and `S`
/// comes before the commits of submodules that a repository around them points to,
/// a line for each, in its index and in its last commit.
///
/// A submodule that was taken out of the index can still have its repository in its
/// own directory, so those of the last commit are looked at too, and any repository
/// that is untracked or ignored: of directories, `ls-files --others` lists no
/// others, and bare repositories are found by their `HEAD` file (whether tracked,
/// untracked, or ignored). One of those with its repository outside the worktree
/// can be a worktree of another, which stays; one whose repository is inside the
/// worktree goes with it.
///
/// A submodule can be told of twice: git keeps most in the worktree's `modules`,
/// but one can have its repository in its own directory. The folders are written
/// as git does, for git to find them on Windows too.
const SUBMODULES_SCRIPT_BODY: &str = r#"
# Discard stderr on the host: `submodule_work_for` never reads it, and Git
# diagnostics in ignored repositories can carry credentials.
exec 2>/dev/null
mode=${1:-all}
need_commits=0
need_uncommitted=0
case $mode in
  all) need_commits=1; need_uncommitted=1 ;;
  commits) need_commits=1 ;;
  uncommitted) need_uncommitted=1 ;;
  *) exit 2 ;;
esac
is_inside() {
  case $1 in
    "$2" | "$2"/*) return 0 ;;
  esac
  [ "$2" = / ]
}
set_real() {
  real=$(cd -P -- "$1" 2>/dev/null && pwd -P && echo .) || return 1
  real=${real%"$nl."}
}
# Scrub free-form text (subjects, clone/pull URLs, author names/emails, branch
# names) from reflog entries on the host so credentials never leave the host.
scrub_file_log() {
  [ -s "$1" ] || return 0
  missing_nl=0
  if [ -n "$(tail -c 1 -- "$1")" ]; then missing_nl=1; fi
  LC_ALL=C awk -v missing_nl="$missing_nl" '
    function is_id(s) {
      return (length(s) == 40 || length(s) == 64) && s ~ /^[0-9a-f]+$/
    }
    function is_when(w,   t, tz) {
      t = index(w, "\t")
      tz = t > 0 ? substr(w, 1, t - 1) : w
      return tz ~ /^ [0-9]+ [+-][0-9][0-9][0-9][0-9]$/
    }
    function rindex(s, ch,   p, rem, pos) {
      pos = 0
      rem = s
      while ((p = index(rem, ch)) > 0) {
        pos += p
        rem = substr(rem, p + 1)
      }
      return pos
    }
    function is_end(text,   gt) {
      gt = rindex(text, ">")
      return gt > 0 && is_when(substr(text, gt + 1))
    }
    function dummy_id(len, avoid,   ch, s) {
      ch = (substr(avoid, 1, 1) == "0") ? "1" : "0"
      s = ch ch ch ch ch ch ch ch ch ch
      s = s s s s
      if (len == 64) s = s ch ch ch ch ch ch ch ch ch ch ch ch ch ch ch ch ch ch ch ch ch ch ch ch
      return s
    }
    function trim_ws_end(s) {
      # Mirror Rust `str::trim_end` (all Unicode White_Space code points) under
      # LC_ALL=C without POSIX bracket classes or high-byte char ranges.
      sub(/([ \t\r\v\f]|\302\205|\302\240|\341\232\200|\342\200\200|\342\200\201|\342\200\202|\342\200\203|\342\200\204|\342\200\205|\342\200\206|\342\200\207|\342\200\210|\342\200\211|\342\200\212|\342\200\250|\342\200\251|\342\200\257|\342\201\237|\343\200\200)+$/, "", s)
      return s
    }
    function scrub_msg(m, from,   c, act, rest, cmd, tok) {
      if (m == "") return ""
      c = index(m, ": ")
      if (c > 0) {
        act = substr(m, 1, c - 1)
        rest = substr(m, c + 2)
      } else {
        act = m
        rest = ""
      }
      cmd = act
      sub(/ .*/, "", cmd)
      if (cmd == "clone") return c > 0 ? "clone: " : "clone"
      if (index(m, "commit (initial)") == 1) return c > 0 ? "commit (initial): " : "commit (initial)"
      if (cmd == "reset") return "reset: "
      if (cmd == "checkout") {
        if (c > 0 && index(rest, "moving from ") == 1) {
          tok = substr(rest, 13)
          sub(/ .*/, "", tok)
          if (tok == from && is_id(tok)) return "checkout: moving from " tok
        }
        return "checkout: "
      }
      if (cmd == "merge" || cmd == "pull" || cmd == "rebase") {
        if (act ~ / \(start\)$/) return cmd " (start): "
        if (tolower(rest) == "fast-forward") return cmd ": Fast-forward"
        return "commit: "
      }
      return "commit: "
    }
    function valid_line(line,   gt, who, when, sp1, sp2, from, to, name, lt, n, parts, i, t, msg, c, act, cmd, has_subj, lt2, before, last, n2, bp, pre, nw, wp, w, to_len, can_name, has_other, sm, out_name) {
      gt = index(line, ">")
      if (gt == 0) return 0
      who = substr(line, 1, gt - 1)
      when = substr(line, gt + 1)
      sp1 = index(who, " ")
      if (sp1 == 0) return 0
      from = substr(who, 1, sp1 - 1)
      who = substr(who, sp1 + 1)
      sp2 = index(who, " ")
      if (sp2 == 0) return 0
      to = substr(who, 1, sp2 - 1)
      name = substr(who, sp2 + 1)
      to_len = length(to)
      if (!is_id(from) || !is_id(to) || length(from) != to_len) return 0
      lt = index(name, "<")
      if (lt == 0 || index(substr(name, lt + 1), "<") != 0) return 0
      if (lt != 1 && substr(name, lt - 1, 1) != " ") return 0
      n = split(name, parts, "[ ]")
      for (i = 1; i <= n; i++) {
        if (is_id(parts[i])) return 0
      }
      if (!is_when(when)) return 0
      t = index(when, "\t")
      msg = t > 0 ? substr(when, t + 1) : ""
      # Mirror LogEntry::has_another and LogEntry::can_have_another.
      has_other = 0
      can_name = 0
      pre = trim_ws_end(substr(name, 1, lt - 1))
      nw = split(pre, wp, "[ ]")
      for (i = 1; i < nw; i++) {
        w = wp[i]
        if (length(w) >= to_len) {
          if (substr(w, length(w) - to_len + 1) == to) has_other = 1
          if (is_id(substr(w, length(w) - to_len + 1))) can_name = 1
        }
      }
      has_subj = 0
      c = index(msg, ": ")
      if (c > 0) {
        act = substr(msg, 1, c - 1)
        cmd = act
        sub(/ .*/, "", cmd)
        if (cmd == "commit" || cmd == "cherry-pick" || cmd == "revert" || cmd == "am" || cmd == "rebase" || cmd == "pull") {
          has_subj = 1
        }
      }
      lt2 = rindex(msg, "\t")
      if (lt2 > 0) {
        before = substr(msg, 1, lt2 - 1)
        last = substr(msg, lt2 + 1)
        n2 = split(before, bp, "\t")
        for (i = 1; i <= n2; i++) {
          if (is_end(bp[i])) has_other = 1
        }
      } else {
        last = msg
      }
      if (is_end(last) && !has_subj) has_other = 1
      if (has_other) return 0
      # Keep a trailing word before `<>` so `LogEntry::words_before_a_name`
      # still sees the placeholder ID when `can_name` is set.
      out_name = can_name ? ("x" dummy_id(to_len, to) " x <>") : "<>"
      scrubbed = from " " to " " out_name " 0 +0000"
      if (t > 0) {
        sm = scrub_msg(msg, from)
        if (is_end(msg)) sm = sm " > 0 +0000"
        scrubbed = scrubbed "\t" sm
      }
      return 1
    }
    {
      if (NR > 1) printf "\n"
      if (valid_line($0)) printf "%s", scrubbed
      else printf "damaged"
    }
    END {
      if (NR > 0 && missing_nl == 0) printf "\n"
    }
  ' < "$1"
}
scrub_reflog() {
  LC_ALL=C awk '
    function is_id(s) {
      return (length(s) == 40 || length(s) == 64) && s ~ /^[0-9a-f]+$/
    }
    function repeat_f(n,   s) {
      s = "ffffffffffffffffffffffffffffffffffffffff"
      return (n == 64) ? (s "ffffffffffffffffffffffff") : s
    }
    function scrub_msg(m, prev_to, to_len,   c, act, rest, cmd, tok) {
      if (m == "") return ""
      c = index(m, ": ")
      if (c > 0) {
        act = substr(m, 1, c - 1)
        rest = substr(m, c + 2)
      } else {
        act = m
        rest = ""
      }
      cmd = act
      sub(/ .*/, "", cmd)
      if (cmd == "clone") return c > 0 ? "clone: " : "clone"
      if (index(m, "commit (initial)") == 1) return c > 0 ? "commit (initial): " : "commit (initial)"
      if (cmd == "reset") return "reset: "
      if (cmd == "checkout") {
        if (c > 0 && index(rest, "moving from ") == 1) {
          tok = substr(rest, 13)
          sub(/ .*/, "", tok)
          if (length(tok) == to_len && is_id(tok)) {
            if (tok == prev_to) return "checkout: moving from " prev_to
            return "checkout: moving from " repeat_f(to_len)
          }
        }
        return "checkout: "
      }
      if (cmd == "merge" || cmd == "pull" || cmd == "rebase") {
        if (act ~ / \(start\)$/) return cmd " (start): "
        if (tolower(rest) == "fast-forward") return cmd ": Fast-forward"
        return "commit: "
      }
      return "commit: "
    }
    {
      t1 = index($0, "\t")
      if (t1 == 0) { count++; bad[count] = 1; next }
      to = substr($0, 1, t1 - 1)
      if (!is_id(to)) { count++; bad[count] = 1; next }
      rest = substr($0, t1 + 1)
      t2 = index(rest, "\t")
      if (t2 == 0) { count++; bad[count] = 1; next }
      at = substr(rest, 1, t2 - 1)
      if (at !~ /^HEAD@\{[0-9]+\}$/) { count++; bad[count] = 1; next }
      count++
      tos[count] = to
      ats[count] = at
      msgs[count] = substr(rest, t2 + 1)
    }
    END {
      for (i = 1; i <= count; i++) {
        if (bad[i]) { printf "damaged\n"; continue }
        prev_to = (i < count && !bad[i + 1]) ? tos[i + 1] : ""
        printf "%s\t%s\t%s\n", tos[i], ats[i], scrub_msg(msgs[i], prev_to, length(tos[i]))
      }
    }
  '
}
head_log() {
  on=$(git --git-dir "$1" --work-tree . rev-parse --quiet --verify HEAD)
  case $? in
    0) ;;
    # Before its first commit it is on a branch. Of one that is damaged git can say
    # no more than that there is no commit.
    1) if git --git-dir "$1" --work-tree . symbolic-ref --quiet HEAD > /dev/null; then on=; else on=X; fi ;;
    *) on=X ;;
  esac
  printf 'H%s\0' "$on"
  if [ -f "$1/logs/HEAD" ]; then
    if [ ! -r "$1/logs/HEAD" ]; then
      printf X
    elif ! LC_ALL=C tr -d '\0' < "$1/logs/HEAD" | cmp -s - "$1/logs/HEAD"; then
      printf '!\0'
      return 0
    else
      printf L; scrub_file_log "$1/logs/HEAD" || printf '\0X'
    fi
  elif [ -e "$1/logs/HEAD" ] || { [ -e "$1/logs" ] && [ ! -x "$1/logs/" ]; }; then
    printf X
  elif [ -d "$1/reftable" ]; then
    # Git can print nothing of a damaged one and call it a success. One that is
    # there can be empty, and there is none before a commit.
    log=$(git --git-dir "$1" --work-tree . reflog show --no-show-signature --date=unix \
      --format=%H%x09%gd%x09%gs HEAD --)
    shown=$?
    if [ -n "$log" ]; then
      log=$(printf '%s\n' "$log" | scrub_reflog) || shown=1
    fi
    printf 'R%s' "$log"
    if [ $shown != 0 ] || [ -z "$log" ]; then
      git --git-dir "$1" --work-tree . reflog exists HEAD
      case "$? $shown $on" in '0 0 '* | '1 '*' ') ;; *) printf '\0X' ;; esac
    fi
  else
    printf L
  fi
  printf '\0'
}
tell() (
  printf 'G%s\0A%s\0' "$1" "$2"
  head_log "$1"
  for at in "$1"/worktrees/*; do
    if [ -d "$at" ]; then head_log "$at"; fi
  done
)
head_links() {
  if git --git-dir "$1" --work-tree . rev-parse --quiet --verify HEAD > /dev/null; then
    ids=$({
      git --git-dir "$1" --work-tree . ls-tree -r --full-tree HEAD || echo '160000 commit !'
    } | LC_ALL=C sed -n 's/^160000 commit \([0-9a-f!]*\).*/\1/p')
    case $ids in *!*) printf '!\0' ;; *) printf 'S%s\0' "$ids" ;; esac
  fi
}
stored() (
  [ -d "$1" ] || return 0
  for at in "$1"/* "$1"/.[!.]* "$1"/..?*; do
    if [ -L "$at" ] || [ ! -d "$at" ]; then continue; fi
    if [ -f "$at/HEAD" ] && [ -d "$at/objects" ]; then
      stored "$at/modules" "$at"
      tell "$at" "$2"
      head_links "$at"
    else
      stored "$at" "$2"
    fi
  done
)
stored_if_new() {
  [ -d "$2/modules" ] || return 0
  if is_inside "$1" "$own_real/modules"; then return 0; fi
  stored "$2/modules" "$2"
}
cr=$(printf '\r')
# Said outright, as one whose directory was renamed names the old one.
in_it() { at_top=$1; shift; git -C "$at_top" --git-dir .git --work-tree . "$@"; }
checked_out() (
  tracked=$({
    in_it "$1" -c core.quotePath=false ls-files --stage || printf '160000 %s"\n' "$tab"
    if in_it "$1" rev-parse --quiet --verify HEAD > /dev/null; then
      in_it "$1" -c core.quotePath=false ls-tree -r HEAD || printf '160000 %s"\n' "$tab"
    fi
  } | LC_ALL=C sed -n \
    -e 's/^160000 //p' \
    -e "s/^1[02]0[0-7][0-7][0-7] [^$tab]*$tab\(.*\/HEAD\"\{0,1\}\)$/H\1/p")
  links=$(printf '%s\n' "$tracked" | LC_ALL=C sed -e '/^H/d' -e 's/^commit //')
  if [ "$need_commits" = 1 ]; then printf 'S%s\0' "$links"; fi
  {
    printf '%s\n' "$links" | LC_ALL=C sed -n "s/^[^$tab]*$tab/T/p"
    if [ "$need_commits" = 1 ]; then
      printf '%s\n' "$tracked" | LC_ALL=C sed -n 's/^H/B/p'
      { in_it "$1" -c core.quotePath=false ls-files --others --exclude-standard || echo '"/'; } |
        LC_ALL=C sed -n -e 's/^\(.*\/"\{0,1\}\)$/O\1/p' -e 's/^\(.*\/HEAD"\{0,1\}\)$/B\1/p'
    elif [ "$need_uncommitted" = 1 ]; then
      { in_it "$1" -c core.quotePath=false ls-files --others --exclude-standard || echo '"/'; } |
        LC_ALL=C sed -n 's/^\(.*\/"\{0,1\}\)$/O\1/p'
    fi
    { in_it "$1" -c core.quotePath=false ls-files --others --ignored --exclude-standard || echo '"/'; } |
      if [ "$need_commits" = 1 ]; then
        LC_ALL=C sed -n -e 's/^\(.*\/"\{0,1\}\)$/I\1/p' -e 's/^\(.*\/HEAD"\{0,1\}\)$/B\1/p'
      else
        LC_ALL=C sed -n 's/^\(.*\/"\{0,1\}\)$/I\1/p'
      fi
  } | LC_ALL=C sort -u |
    while IFS= read -r entry; do
      kind=${entry%"${entry#?}"}
      at=${entry#?}
      if [ "$kind" = B ]; then
        case $at in
          '') continue ;;
          \"*) unquote "$at" || { printf '!\0'; continue; }; at=$unquoted ;;
        esac
        bare=${at%/HEAD}
        { [ -f "$1/$bare/HEAD" ] || [ -L "$1/$bare/HEAD" ]; } && [ -d "$1/$bare/objects" ] || continue
        git -C "$1/$bare" rev-parse --resolve-git-dir . > /dev/null 2>&1 || continue
        dir=$(git -C "$1/$bare" --git-dir . rev-parse --absolute-git-dir) || { printf '!\0'; continue; }
        set_real "$dir" || { printf '!\0'; continue; }
        if is_inside "$real" "$top" || is_inside "$real" "$own_real"; then
          tell "$dir" "$2"
          if [ -d "$dir/modules" ]; then
            head_links "$dir"
            stored_if_new "$real" "$dir"
          fi
        fi
        continue
      fi
      case $at in '') continue ;; \"*) printf '!\0'; continue ;; esac
      at=${at%/}
      [ -e "$1/$at/.git" ] || continue
      if [ "$need_uncommitted" = 1 ]; then
        if [ "$kind" = I ]; then
          changes=$(in_it "$1/$at" status --porcelain --untracked-files=normal --ignore-submodules=none) || { printf '!\0'; continue; }
          if [ -n "$changes" ]; then
            printf 'U\0'
          else
            edits=$(marked_edits "$1/$at" --git-dir .git --work-tree .) || { printf '!\0'; continue; }
            [ -z "$edits" ] || printf 'U\0'
          fi
        else
          edits=$(marked_edits "$1/$at" --git-dir .git --work-tree .) || { printf '!\0'; continue; }
          [ -z "$edits" ] || printf 'U\0'
        fi
      fi
      dir=$2
      if [ "$need_commits" = 1 ]; then
        dir=$(in_it "$1/$at" rev-parse --absolute-git-dir) || { printf '!\0'; continue; }
        set_real "$dir" || { printf '!\0'; continue; }
        if [ "$kind" = T ]; then
          tell "$dir" "$2"
          stored_if_new "$real" "$dir"
        elif is_inside "$real" "$top" || is_inside "$real" "$own_real"; then
          tell_dir=$dir
          tell_real=$real
          is_elsewhere=0
          if [ -f "$dir/commondir" ]; then
            common=
            IFS= read -r common < "$dir/commondir" || [ -n "$common" ] || { printf '!\0'; continue; }
            common=${common%"$cr"}
            case $common in /* | ?:[\\/]*) ;; *) common=$dir/$common ;; esac
            if set_real "$common"; then
              if is_inside "$real" "$top" || is_inside "$real" "$own_real"; then
                tell_dir=$(git -C "$common" --git-dir . rev-parse --absolute-git-dir) || { printf '!\0'; continue; }
                tell_real=$real
              else
                is_elsewhere=1
              fi
            fi
          fi
          if [ "$is_elsewhere" = 0 ]; then
            tell "$tell_dir" "$2"
            stored_if_new "$tell_real" "$tell_dir"
            dir=$tell_dir
          fi
        fi
      fi
      checked_out "$1/$at" "$dir"
    done
)
set_real . || exit 2
top=$real
own=$(git rev-parse --absolute-git-dir) || exit 2
set_real "$own" || exit 2
own_real=$real
if [ "$need_commits" = 1 ]; then stored "$own/modules" "$own"; fi
checked_out . "$own"
printf '.\0'"#;

/// Run with git's arguments: prints the commits of submodules that the lines of
/// [`GITLINK_HISTORY`] tell of, and `!` if git failed. Those lines can be far too many
/// to send.
const GITLINK_HISTORY_SCRIPT: &str = r#"
{ git "$@" 2>/dev/null || echo '!'; } | LC_ALL=C sed -n \
  -e 's/^::*[0-7 ]*160000 \([0-9a-f]\{40,\} \)*[A-Z].*/\1/p' -e '/^!$/p' | LC_ALL=C sort -u"#;

/// Run `git config --type=expiry-date --get-regexp` on the host with stderr
/// discarded and config key names stripped so neither invalid-value diagnostics
/// nor per-ref `[gc "<ref>"]` patterns leave the host.
const HOST_EXPIRY_CONFIG_SCRIPT: &str = r#"
out=$(git "$@" 2>/dev/null) || exit $?
[ -z "$out" ] || printf '%s\n' "$out" | LC_ALL=C awk 'NF && $NF ~ /^[0-9]+$/ { print $NF }'
"#;

/// Run a follow-up read-only `git` query on the host with stderr discarded so
/// raw Git diagnostics never cross SSH.
const HOST_QUIET_GIT_SCRIPT: &str = r#"exec git "$@" 2>/dev/null"#;

/// The commits of submodules that any commit of a repository on a host points to.
fn recorded_ever(
    runner: &dyn HostRunner,
    worktree: &str,
    git_dir: &str,
) -> Result<BTreeSet<String>, String> {
    let script = ["/bin/sh", "-c", GITLINK_HISTORY_SCRIPT, "sh"];
    let in_it = ["--git-dir", git_dir, "--work-tree", "."];
    let argv = [&script[..], &in_it, &GITLINK_HISTORY].concat();
    let out = runner.run(&argv, Some(worktree), SLOW)?;
    let ids: BTreeSet<String> = out.stdout.lines().map(|id| id.trim().to_owned()).collect();
    if !out.succeeded() || out.truncated || ids.contains("!") {
        return Err("The host could not read the history around a submodule".to_owned());
    }
    Ok(ids)
}

/// Whether removing a worktree would delete work in a submodule or another
/// repository in it that the worktree's own `git status` does not report:
/// commits or stashes on no remote branch, or uncommitted changes in an
/// ignored repository. As for one here ([`crate::vcs::VcsProvider::submodule_work`]).
pub fn submodule_work(runner: &dyn HostRunner, worktree: &str) -> Result<SubmoduleWork, String> {
    submodule_work_for(runner, worktree, true, true)
}

/// Whether removing a worktree would delete the only copy of commits or stashes
/// made in a submodule or another repository in it, of which `git status` says
/// nothing: that repository is deleted with it. As for one here
/// ([`crate::vcs::VcsProvider::has_commits_only_in_submodules`]).
pub fn has_commits_only_in_submodules(
    runner: &dyn HostRunner,
    worktree: &str,
) -> Result<bool, String> {
    Ok(submodule_work_for(runner, worktree, false, true)?.commits)
}

fn submodule_work_for(
    runner: &dyn HostRunner,
    worktree: &str,
    check_uncommitted: bool,
    check_commits: bool,
) -> Result<SubmoduleWork, String> {
    if !check_uncommitted && !check_commits {
        return Ok(SubmoduleWork::default());
    }
    let mode = match (check_uncommitted, check_commits) {
        (true, true) => "all",
        (false, true) => "commits",
        (true, false) => "uncommitted",
        (false, false) => unreachable!(),
    };
    let unsure = || "The host could not say what the submodules in it have".to_owned();
    let script = format!("{MARKED_EDITS_SH}{SUBMODULES_SCRIPT_BODY}");
    let out = runner.run(&["/bin/sh", "-c", &script, "sh", mode], Some(worktree), SLOW)?;
    // What a commit is called in a log need not be UTF-8, which does not matter.
    // A folder that is not cannot be asked about: with what stands for its bytes
    // it can be called what another is.
    let told = out.stdout.strip_suffix(".\0").filter(|_| out.succeeded() && !out.truncated);
    let mut repositories: Vec<(&str, &str, Vec<Head>)> = Vec::new();
    let mut recorded = BTreeSet::new();
    let mut uncommitted = false;
    let mut has_log = false;
    let mut in_repo = false;
    for record in told.ok_or_else(unsure)?.split_terminator('\0') {
        let heads = in_repo.then(|| repositories.last_mut().map(|(_, _, heads)| heads)).flatten();
        // A damaged log can have a NUL in it, and what follows look like another.
        let is_second = has_log && matches!(record.get(..1), Some("L" | "R"));
        has_log = matches!(record.get(..1), Some("L" | "R"));
        if is_second {
            return Err(unsure());
        }
        match (record.get(..1), heads) {
            (Some("G" | "A" | "S"), _) if out.may_be_replaced(record) => {
                return Err(unsure());
            }
            (Some("U"), _) if record == "U" => {
                uncommitted = true;
                in_repo = false;
            }
            (Some("S"), _) => {
                let ids = record[1..].lines().filter_map(|link| link.split([' ', '\t']).next());
                recorded.extend(ids.map(str::to_owned));
                in_repo = false;
            }
            (Some("G"), _) => {
                repositories.push((&record[1..], "", Vec::new()));
                in_repo = true;
            }
            // It comes right after its `G`. Any other is what a damaged log has in it.
            (Some("A"), Some(_)) => match repositories.last_mut() {
                Some((_, around, heads)) if around.is_empty() && heads.is_empty() => {
                    *around = &record[1..];
                }
                _ => return Err(unsure()),
            },
            (Some("H"), Some(heads)) => {
                let is_damaged = &record[1..] == "X";
                let on = Some(record[1..].to_owned()).filter(|on| !on.is_empty() && !is_damaged);
                if !on.as_ref().is_none_or(|on| on.bytes().all(|byte| byte.is_ascii_hexdigit())) {
                    return Err(unsure());
                }
                heads.push(Head { on, is_damaged, log: LogText::File(String::new()) });
            }
            (Some(kind), Some(heads)) => match (kind, heads.last_mut()) {
                ("L", Some(head)) => head.log = LogText::File(record[1..].to_owned()),
                ("R", Some(head)) => head.log = LogText::Reflog(record[1..].to_owned()),
                ("X", Some(head)) => head.is_damaged = true,
                _ => return Err(unsure()),
            },
            _ => return Err(unsure()),
        }
    }
    if !check_commits {
        return Ok(SubmoduleWork { commits: false, uncommitted });
    }
    // One can be told of twice, and be in another repository each time.
    let mut around: BTreeMap<(&str, Vec<Head>), BTreeSet<&str>> = BTreeMap::new();
    for (git_dir, in_one, heads) in repositories {
        around.entry((git_dir, heads)).or_default().insert(in_one);
    }
    for ((git_dir, heads), around) in &around {
        // Its own work tree can be gone, which is an error. Any other will do.
        // Run through a quiet host wrapper so neither raw Git stderr nor
        // per-ref `gc.<ref>.reflogExpireUnreachable` keys leave the host.
        let run = |args: &[&str]| {
            let script =
                if matches!(args, ["-c", _, "config", ..]) || args.first() == Some(&"config") {
                    HOST_EXPIRY_CONFIG_SCRIPT
                } else {
                    HOST_QUIET_GIT_SCRIPT
                };
            let argv =
                [&["/bin/sh", "-c", script, "sh", "--git-dir", git_dir, "--work-tree", "."], args]
                    .concat();
            let out = runner.run(&argv, Some(worktree), SLOW)?;
            if out.succeeded() && out.is_complete_utf8() { Ok(out.stdout) } else { Err(unsure()) }
        };
        let ever = || {
            let mut ever = BTreeSet::new();
            for git_dir in around {
                ever.append(&mut recorded_ever(runner, worktree, git_dir)?);
            }
            Ok(ever)
        };
        if crate::vcs::has_own_commits(run, heads, &recorded, ever)? {
            return Ok(SubmoduleWork { commits: true, uncommitted });
        }
    }
    Ok(SubmoduleWork { commits: false, uncommitted })
}

/// What may be lost with a worktree that is removed from a machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostRemoval {
    /// Nothing. Git keeps one with uncommitted changes, and any with submodules.
    Unforced,
    /// Nothing either, but one with submodules goes too: somebody was told that it
    /// has nothing to lose.
    Clean,
    /// Its uncommitted changes, but no commits or stashes that only a submodule
    /// or another repository in it has.
    WithChanges,
    /// Those commits and stashes, but no uncommitted changes.
    WithCommits,
    /// Everything.
    Forced,
}

impl HostRemoval {
    /// What was agreed to by somebody who was told whether it has uncommitted
    /// changes and whether a submodule has commits of its own, or, for `None`,
    /// that this could not be found out and any would be lost.
    pub fn agreed(changes: Option<bool>, submodules: Option<bool>) -> Self {
        match (changes, submodules) {
            (Some(false), Some(false)) => HostRemoval::Clean,
            (_, Some(false)) => HostRemoval::WithChanges,
            (Some(false), _) => HostRemoval::WithCommits,
            _ => HostRemoval::Forced,
        }
    }
}

/// Delete a local branch on a host in a single script so checkout, rebase/bisect,
/// ref deletion, post-delete verification, and config cleanup do not span multiple
/// network round-trips.
///
/// Arguments: `$1` = `--git-common-dir`, `$2` = branch name, `$3` = expected commit,
/// `$4` = repository main checkout path, `$5` = POSIX ERE matching local config keys
/// of `branch.<name>`.
///
/// Exit codes:
/// - `0`: deleted (and local branch config removed when unchanged and not recreated).
/// - `10`: checked out in a worktree (stdout is its path, without trailing newline).
/// - `11`: a worktree is in the middle of a rebase or bisect of this branch.
/// - `12`: `git update-ref --no-deref -d` failed (stderr has git's message).
/// - `13`: checked out in a worktree during deletion and restoring the ref failed (stdout is path).
/// - `14`: rebase/bisect started during deletion and restoring the ref failed.
/// - `15`: post-delete verification failed and restoring the ref failed.
/// - `16`: a checkout or index update is in progress in a worktree (stdout is its path).
/// - `17`: a checkout or index update was in progress during deletion and restoring failed (stdout is path).
/// - any other non-zero code: inspection error (fail closed).
const DELETE_BRANCH_SCRIPT: &str = "\
nl='
'
cr=$(printf '\\r')
common=$1
branch=$2
at=$3
repo=$4
cfg_re=$5
ref=\"refs/heads/$branch\"

head_in() {
  dir=$1
  [ -r \"$dir\" ] && [ -x \"$dir\" ] || exit 2
  [ -e \"$dir/HEAD\" ] || return 1
  out=$(git --git-dir=\"$dir\" symbolic-ref -q HEAD 2>/dev/null && echo .)
  rc=$?
  case $rc in
    0) [ \"${out%\"$nl.\"}\" = \"$ref\" ] && return 0 ;;
    1) return 1 ;;
    *) exit 2 ;;
  esac
  return 1
}

worktree_path_of() {
  dir=$1
  if [ \"$dir\" = \"$common\" ]; then
    printf '%s\\n' \"$repo\"
    return 0
  fi
  if [ -r \"$dir/gitdir\" ]; then
    gd=$(cat -- \"$dir/gitdir\" && echo .) || exit 2
    gd=${gd%\"$nl.\"}
    gd=${gd%\"$cr\"}
    gd=${gd%/.git}
    if [ -n \"$gd\" ]; then
      if resolved=$(CDPATH= cd -P -- \"$dir\" 2>/dev/null && CDPATH= cd -P -- \"$gd\" 2>/dev/null && pwd -P && echo .); then
        printf '%s\\n' \"${resolved%\"$nl.\"}\"
      else
        printf '%s\\n' \"$gd\"
      fi
      return 0
    fi
  fi
  printf '%s\\n' \"$dir\"
}

check_checked_out() {
  if head_in \"$common\"; then
    worktree_path_of \"$common\"
    return 0
  fi
  if [ -d \"$common/worktrees\" ]; then
    [ -r \"$common/worktrees\" ] && [ -x \"$common/worktrees\" ] || exit 2
    for dir in \"$common/worktrees\"/* \"$common/worktrees\"/.*; do
      case $dir in */. | */..) continue ;; esac
      [ -d \"$dir\" ] || continue
      if head_in \"$dir\"; then
        worktree_path_of \"$dir\"
        return 0
      fi
    done
  fi
  return 1
}

check_file() {
  [ -e \"$1\" ] || return 1
  [ -f \"$1\" ] || return 1
  [ -r \"$1\" ] || exit 2
  while IFS= read -r line || [ -n \"$line\" ]; do
    [ \"$line\" = \"$2\" ] && return 0
    :
  done < \"$1\" || exit 2
  return 1
}

check_sub() {
  [ -d \"$1\" ] || return 0
  [ -r \"$1\" ] && [ -x \"$1\" ] || exit 2
}

check_state_dir() {
  [ -r \"$1\" ] && [ -x \"$1\" ] || exit 2
  check_sub \"$1/rebase-merge\"
  check_sub \"$1/rebase-apply\"
  check_file \"$1/rebase-merge/head-name\" \"$ref\" ||
  check_file \"$1/rebase-apply/head-name\" \"$ref\" ||
  check_file \"$1/rebase-merge/update-refs\" \"$ref\" ||
  check_file \"$1/BISECT_START\" \"$branch\"
}

check_rebased_or_bisected() {
  check_state_dir \"$common\" && return 0
  if [ -d \"$common/worktrees\" ]; then
    [ -r \"$common/worktrees\" ] && [ -x \"$common/worktrees\" ] || exit 2
    for dir in \"$common/worktrees\"/* \"$common/worktrees\"/.*; do
      case $dir in */. | */..) continue ;; esac
      [ -d \"$dir\" ] || continue
      check_state_dir \"$dir\" && return 0
    done
  fi
  return 1
}

dump_branch_config() {
  git config --local --null --get-regexp \"$cfg_re\" 2>/dev/null
  rc=$?
  case $rc in
    0) printf '0' ;;
    1) printf '1' ;;
    *) printf 'E' ;;
  esac
}

read_branch_config() {
  out=$(dump_branch_config | LC_ALL=C od -An -v -tx1 | tr -d ' \\t\\n') || return 1
  case $out in
    *30) printf '%s' \"$out\"; return 0 ;;
    31) return 0 ;;
    *) return 1 ;;
  esac
}

restore_if_absent() {
  if git update-ref --no-deref \"$ref\" \"$at\" \"\" 2>/dev/null; then
    return 0
  fi
  git show-ref --verify --quiet \"$ref\"
}

check_dir_busy() {
  dir=$1
  [ -r \"$dir\" ] && [ -x \"$dir\" ] || exit 2
  check_sub \"$dir/reftable\"
  [ -e \"$dir/index.lock\" ] || [ -e \"$dir/HEAD.lock\" ] || [ -e \"$dir/reftable/tables.list.lock\" ]
}

check_busy() {
  if check_dir_busy \"$common\"; then
    worktree_path_of \"$common\"
    return 0
  fi
  if [ -d \"$common/worktrees\" ]; then
    [ -r \"$common/worktrees\" ] && [ -x \"$common/worktrees\" ] || exit 2
    for dir in \"$common/worktrees\"/* \"$common/worktrees\"/.*; do
      case $dir in */. | */..) continue ;; esac
      [ -d \"$dir\" ] || continue
      if check_dir_busy \"$dir\"; then
        worktree_path_of \"$dir\"
        return 0
      fi
    done
  fi
  return 1
}

wait_until_quiet() {
  busy=$(check_busy && echo .)
  rc=$?
  case $rc in
    0) ;;
    1) return 1 ;;
    *) exit 2 ;;
  esac
  if sleep 0.05 2>/dev/null; then
    step=0.05
    tries=40
  else
    step=1
    tries=2
  fi
  while [ \"$tries\" -gt 0 ]; do
    busy=$(check_busy && echo .)
    rc=$?
    case $rc in
      0) ;;
      1)
        sleep \"$step\"
        busy=$(check_busy && echo .)
        rc=$?
        case $rc in
          0) ;;
          1) return 1 ;;
          *) exit 2 ;;
        esac
        ;;
      *) exit 2 ;;
    esac
    tries=$((tries - 1))
    [ \"$tries\" -gt 0 ] && sleep \"$step\"
  done
  printf '%s\\n' \"${busy%\"$nl.\"}\"
  return 0
}

pre_check_head() {
  busy=$(wait_until_quiet && echo .)
  rc=$?
  case $rc in
    0) printf '%s' \"${busy%\"$nl.\"}\"; exit 16 ;;
    1) ;;
    *) exit 2 ;;
  esac

  used=$(check_checked_out && echo .)
  rc=$?
  case $rc in
    0) printf '%s' \"${used%\"$nl.\"}\"; exit 10 ;;
    1) ;;
    *) exit 2 ;;
  esac
}

post_check_head() {
  busy=$(wait_until_quiet && echo .)
  rc=$?
  case $rc in
    0)
      if restore_if_absent; then
        printf '%s' \"${busy%\"$nl.\"}\"
        exit 16
      fi
      printf '%s' \"${busy%\"$nl.\"}\"
      exit 17
      ;;
    1) ;;
    *)
      if restore_if_absent; then
        exit 2
      fi
      exit 15
      ;;
  esac

  used=$(check_checked_out && echo .)
  rc=$?
  case $rc in
    0)
      if restore_if_absent; then
        printf '%s' \"${used%\"$nl.\"}\"
        exit 10
      fi
      printf '%s' \"${used%\"$nl.\"}\"
      exit 13
      ;;
    1) ;;
    *)
      if restore_if_absent; then
        exit 2
      fi
      exit 15
      ;;
  esac
}

pre_check_head

check_rebased_or_bisected
rc=$?
case $rc in
  0) exit 11 ;;
  1) ;;
  *) exit 2 ;;
esac

pre_check_head

has_cfg=0
if before_cfg=$(read_branch_config) && [ -n \"$before_cfg\" ]; then
  has_cfg=1
fi

if ! git update-ref --no-deref -d \"$ref\" \"$at\"; then
  exit 12
fi

post_check_head

check_rebased_or_bisected
rc=$?
case $rc in
  0)
    if restore_if_absent; then
      exit 11
    fi
    exit 14
    ;;
  1) ;;
  *)
    if restore_if_absent; then
      exit 2
    fi
    exit 15
    ;;
esac

post_check_head

if [ \"$has_cfg\" -eq 1 ]; then
  git show-ref --verify --quiet \"$ref\"
  if [ $? -eq 1 ]; then
    if after_cfg=$(read_branch_config) && [ \"$after_cfg\" = \"$before_cfg\" ]; then
      git config --local --remove-section \"branch.$branch\" 2>/dev/null || :
    fi
  fi
fi
exit 0";

/// Escape POSIX ERE metacharacters in `text` for `git config --get-regexp`.
fn escape_posix_ere(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(
            ch,
            '.' | '[' | ']' | '^' | '$' | '*' | '+' | '?' | '{' | '}' | '|' | '(' | ')' | '\\'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Delete a local branch in `repo` only if it still points to `branch.at`,
/// is not checked out in any worktree, and is not being rebased or bisected.
fn delete_branch(runner: &dyn HostRunner, repo: &str, branch: &BranchAt) -> Result<(), String> {
    let BranchAt { name, at } = branch;
    if !is_branch_name(name) {
        return Err("That is not a branch's name".to_owned());
    }
    let at = printed_commit(at).map_err(|_| "The branch's commit was not valid".to_owned())?;
    if at.bytes().all(|b| b == b'0') {
        return Err("The branch's commit was not valid".to_owned());
    }
    // `git branch -D` cannot be told which commit is expected. What it does
    // besides is done here in one host script: it keeps a branch another
    // worktree is on or will go back to (re-checking and restoring if a
    // checkout or rebase slipped in before `update-ref -d`), and removes the
    // branch's settings only if it had settings before deletion and was not
    // recreated afterwards.
    let Some(common) = ask_for_path(runner, repo, "--git-common-dir")? else {
        return Err(format!("{repo} is not a git repository"));
    };
    let cfg_re = format!("^branch\\.{}\\.[^.]+$", escape_posix_ere(name));
    let argv = ["/bin/sh", "-c", DELETE_BRANCH_SCRIPT, "_", &common, name, at, repo, &cfg_re];
    let out = runner.run(&argv, Some(repo), QUICK)?;
    match out.code {
        Some(0) => Ok(()),
        Some(10) => {
            out.require_complete_utf8("checking branch worktrees")?;
            Err(format!("it is checked out at {}", shown_host_path(&out.stdout)))
        }
        Some(11) => Err("a worktree is in the middle of a rebase or bisect of it".to_owned()),
        Some(12) => {
            let moved = matches!(
                branch_target(runner, repo, name),
                Ok(Some(now)) if !now.eq_ignore_ascii_case(at)
            );
            if moved {
                return Err(BRANCH_MOVED_ERROR.to_owned());
            }
            let reason = out.reason();
            Err(if reason.is_empty() { "git update-ref failed".to_owned() } else { reason })
        }
        Some(13) => {
            let where_checked_out = match out.require_complete_utf8("checking branch worktrees") {
                Ok(()) => format!("at {}", shown_host_path(&out.stdout)),
                Err(_) => "in another worktree".to_owned(),
            };
            Err(format!(
                "it was deleted while checked out {where_checked_out} and could not be restored (previous commit: {at})"
            ))
        }
        Some(14) => Err(format!(
            "it was deleted while a worktree started a rebase or bisect of it and could not be restored (previous commit: {at})"
        )),
        Some(15) => Err(format!(
            "it was deleted, could not be verified afterwards, and could not be restored (previous commit: {at})"
        )),
        Some(16) => {
            let where_busy = match out.require_complete_utf8("checking branch worktrees") {
                Ok(()) => format!("at {}", shown_host_path(&out.stdout)),
                Err(_) => "in another worktree".to_owned(),
            };
            Err(format!("a checkout or index update is in progress {where_busy}"))
        }
        Some(17) => {
            let where_busy = match out.require_complete_utf8("checking branch worktrees") {
                Ok(()) => format!("at {}", shown_host_path(&out.stdout)),
                Err(_) => "in another worktree".to_owned(),
            };
            Err(format!(
                "it was deleted while a checkout or index update was in progress {where_busy} and could not be restored (previous commit: {at})"
            ))
        }
        None => Err("Deleting the branch took too long".to_owned()),
        Some(_) => {
            let reason = out.reason();
            Err(if reason.is_empty() {
                "Could not check whether the branch is in use".to_owned()
            } else {
                reason
            })
        }
    }
}

/// The other worktrees in a listing that are in the folder of `worktree`, by
/// name. Git deletes them with it, without a word if they are in a folder that
/// is ignored, such as `.claude/worktrees`.
fn held_in(listed: &HostListing, worktree: &str) -> Option<String> {
    let others = listed.worktrees.iter().chain(&listed.unsure).map(|other| other.path.as_str());
    let held: Vec<&str> = others.filter(|other| crate::worktree::holds(worktree, other)).collect();
    (!held.is_empty()).then(|| names_without_secrets(&held))
}

/// Why a worktree is not removed that holds the others `held`.
fn holds_others(held: &str) -> String {
    format!("It holds other worktrees ({held}). Those have to be deleted first")
}

/// `Err` when the worktree of `repo` that git has at `worktree` would be kept by
/// [`remove_worktree`] for the others in it. To be asked before the user is, and
/// before anything is closed for its removal. Also when that cannot be told, as it
/// would not be removed then either, unless it is gone together with its repository.
pub fn check_holds_no_others(
    runner: &dyn HostRunner,
    repo: &str,
    worktree: &str,
) -> Result<(), String> {
    let listed = match list_worktrees(runner, repo) {
        Ok(listed) => listed,
        Err(_) if is_gone_with_repo(runner, repo, worktree) => return Ok(()),
        Err(said) => return Err(without_sign_ins_of_path(repo, &said)),
    };
    let held = held_in(&listed, worktree).map(|held| holds_others(&held));
    held.map_or(Ok(()), |held| Err(without_sign_ins_of_path(repo, &held)))
}

/// A worktree that is to be removed, and what would be lost with it
/// ([`work_to_lose`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkToLose {
    /// Where git has the worktree: what is to be removed, wherever a link in the
    /// path it is kept by leads by then.
    pub at: String,
    /// Whether it has changes that are not committed, or why that could not be told.
    pub changes: Result<bool, String>,
    /// Whether a submodule or another repository in it has commits or stashes
    /// that are on no remote branch, or may have: also when that could not be told.
    pub commits: bool,
}

/// What would be lost with the worktree of `repo` at `path`, for an agent that
/// asks for it to be archived. `kept` are the other folders on that machine in the
/// sidebar: one in the worktree, also by a link, would go with it. `Err` says why it
/// cannot be archived, whatever is agreed to.
pub fn work_to_lose(
    runner: &dyn HostRunner,
    repo: &str,
    path: &str,
    kept: &[&str],
) -> Result<WorkToLose, String> {
    let shown = |said: String| without_sign_ins_of_path(repo, &said);
    let not_asked =
        |said: String| format!("its host could not be asked about it ({}).", shown(said));
    let at = match worktree_at(runner, repo, path).map_err(not_asked)? {
        FoundAt::Worktree(found) => found.path,
        FoundAt::Nothing => return Err("the worktree is gone.".to_owned()),
        FoundAt::Unsure => return Err(format!("{}.", shown(not_told(path)))),
    };
    let listed = list_worktrees(runner, repo).map_err(not_asked)?;
    if at == listed.main_of(repo) {
        return Err("this is the repository's own folder, not a worktree of it.".to_owned());
    }
    if let Some(held) = held_in(&listed, &at) {
        return Err(format!("it holds other worktrees ({held}). Those have to be archived first."));
    }
    let leads = links_of(runner, kept).map_err(not_asked)?;
    let is_in_it = |folder: &&LinkedFolder| {
        folder.path.as_deref().is_some_and(|there| crate::worktree::holds(&at, there))
    };
    let held: Vec<&str> =
        leads.iter().filter(is_in_it).map(|folder| folder.kept.as_str()).collect();
    if !held.is_empty() {
        return Err(holds_kept_folders(&held));
    }
    // Also without changes: in a folder that is ignored, git deletes a
    // repository with the rest.
    let work = submodule_work(runner, &at);
    let commits = !matches!(work, Ok(SubmoduleWork { commits: false, .. }));
    let changes = match (uncommitted_count(runner, &at), work) {
        (Ok(1..), _) | (_, Ok(SubmoduleWork { uncommitted: true, .. })) => Ok(true),
        (Ok(0), Ok(_)) => Ok(false),
        (Err(error), _) | (_, Err(error)) => Err(shown(error)),
    };
    Ok(WorkToLose { at, changes, commits })
}

/// Why a worktree is not archived that has other folders in the sidebar in it,
/// kept at `paths`.
pub fn holds_kept_folders(paths: &[&str]) -> String {
    format!(
        "it holds other folders in Tempest's sidebar ({}). Those have to be removed first.",
        names_without_secrets(paths)
    )
}

/// How many milliseconds the clock of a machine is ahead of the one here, which
/// says `now_ms`. Up to a second too many, as only whole seconds are told
/// everywhere, and as many as the answer took: what is timed by it looks too old
/// rather than too new.
pub fn clock_ahead(runner: &dyn HostRunner, now_ms: u64) -> Result<i64, String> {
    let out = runner.run(&["date", "+%s"], None, QUICK)?;
    let seconds = out.stdout.trim().parse::<i64>().ok().filter(|_| out.succeeded());
    let seconds = seconds.ok_or_else(|| "The host did not say what time it is".to_owned())?;
    Ok(seconds.saturating_mul(1000).saturating_add(999).saturating_sub_unsigned(now_ms))
}

/// Remove a worktree from a machine: its directory, and its branch when
/// asked, provided the branch still points where it did when it was looked at.
/// The main checkout is never removed. What would be lost with it and
/// `removal` does not allow for keeps it. A branch that could not be deleted is
/// reported, the worktree being gone all the same.
pub fn remove_worktree(
    runner: &dyn HostRunner,
    repo: &str,
    worktree: &str,
    removal: HostRemoval,
    delete_branch: Option<&BranchAt>,
) -> Result<Option<String>, String> {
    // Git can name the clone in what it says, also of a branch.
    let shown = |said: String| without_sign_ins_of_path(repo, &said);
    remove_worktree_and_say(runner, repo, worktree, removal, delete_branch)
        .map(|branch_error| branch_error.map(shown))
        .map_err(shown)
}

fn remove_worktree_and_say(
    runner: &dyn HostRunner,
    repo: &str,
    worktree: &str,
    removal: HostRemoval,
    branch: Option<&BranchAt>,
) -> Result<Option<String>, String> {
    look_for_what_keeps(runner, repo, worktree, removal)?;
    let need_commits = !matches!(removal, HostRemoval::WithCommits | HostRemoval::Forced);
    let remove = |force: &[&str]| {
        let args = [&["worktree", "remove"], force, &["--", worktree]].concat();
        git_ok(runner, repo, &args, SLOW)
    };
    match removal {
        HostRemoval::Unforced => remove(&[])?,
        HostRemoval::WithChanges | HostRemoval::Forced => remove(&["--force"])?,
        // Git itself refuses if it has changes by now. It also refuses one with
        // submodules, and all that `--force` skips besides is that check.
        HostRemoval::Clean | HostRemoval::WithCommits => remove(&[]).or_else(|_| {
            let work = submodule_work_for(runner, worktree, true, need_commits)?;
            if work.uncommitted {
                return Err(HAS_CHANGES.to_owned());
            }
            if need_commits && work.commits {
                return Err(HAS_COMMITS.to_owned());
            }
            let script = format!("{MARKED_EDITS_SH}{REMOVE_UNCHANGED_BODY}");
            let argv = ["/bin/sh", "-c", &script, "sh", worktree];
            let out = runner.run(&argv, Some(repo), SLOW)?;
            match printed_by("worktree", out)? {
                said if said.trim() == "changed" => Err(HAS_CHANGES.to_owned()),
                said => Ok(said),
            }
        })?,
    };
    let Some(branch) = branch else {
        return Ok(None);
    };
    Ok(delete_branch(runner, repo, branch).err())
}

const HAS_CHANGES: &str = "It has uncommitted changes. Delete it again to be asked about them";
const HAS_COMMITS: &str = "A submodule or other repository in it has commits or stashes that are \
                           on no remote branch. Delete it again to be asked about them";

/// `Err` when [`remove_worktree`] would keep the worktree, with `removal` agreed to. To
/// be asked before its tabs are closed, which do not come back. One that is gone
/// together with its repository is not kept.
pub fn check_removal(
    runner: &dyn HostRunner,
    repo: &str,
    worktree: &str,
    removal: HostRemoval,
) -> Result<(), String> {
    match look_for_what_keeps(runner, repo, worktree, removal) {
        Err(_) if is_gone_with_repo(runner, repo, worktree) => Ok(()),
        looked => looked.map_err(|said| without_sign_ins_of_path(repo, &said)),
    }
}

fn look_for_what_keeps(
    runner: &dyn HostRunner,
    repo: &str,
    worktree: &str,
    removal: HostRemoval,
) -> Result<(), String> {
    if worktree == repo {
        return Err("The repository's main checkout is not removed".to_owned());
    }
    let mut listed = list_worktrees(runner, repo)?;
    if listed.moved_main(repo) == Some(worktree) {
        return Err("The repository's main checkout is not removed".to_owned());
    }
    // Only by git's path ([`worktree_at`]): a link can lead to another worktree
    // than the user was asked about.
    ask_whose(runner, repo, &mut listed, worktree)?;
    if !listed.worktrees.iter().any(|listed| listed.path == worktree) {
        return Err(format!("{worktree} is not a worktree of {repo}"));
    }
    if let Some(held) = held_in(&listed, worktree) {
        return Err(holds_others(&held));
    }
    // Made since the user was asked, or since it was looked for. Git itself
    // deletes a repository in a folder that is ignored without a word.
    let need_changes = !matches!(removal, HostRemoval::WithChanges | HostRemoval::Forced);
    let need_commits = !matches!(removal, HostRemoval::WithCommits | HostRemoval::Forced);
    if need_changes || need_commits {
        let work = submodule_work_for(runner, worktree, need_changes, need_commits)?;
        if need_changes && work.uncommitted {
            return Err(HAS_CHANGES.to_owned());
        }
        if need_commits && work.commits {
            return Err(HAS_COMMITS.to_owned());
        }
    }
    if need_changes && uncommitted_count(runner, worktree)? > 0 {
        return Err(HAS_CHANGES.to_owned());
    }
    Ok(())
}

/// Run a repository's prepare script in a new worktree, through the
/// account's login shell so that its start-up files have set `PATH`.
/// `Some` is what went wrong, to be shown ([`without_secrets_in_output`]).
/// Runner errors (`Err`) are also redacted with [`without_secrets_in_output`].
pub fn run_prepare_script(
    runner: &dyn HostRunner,
    script: &str,
    worktree: &str,
) -> Result<Option<String>, String> {
    run_prepare_script_collecting(runner, script, worktree)
        .map(|opt| opt.map(|(message, _secrets)| message))
        .map_err(|(error, _secrets)| error)
}

/// Like [`run_prepare_script`], also returning the extracted secret values from
/// the script output or runner error so a sibling launch error can mask bare
/// copies too.
pub fn run_prepare_script_collecting(
    runner: &dyn HostRunner,
    script: &str,
    worktree: &str,
) -> Result<Option<(String, CollectedSecrets)>, (String, CollectedSecrets)> {
    let line = crate::hosts::login_line("/bin/sh", &["-c".to_owned(), script.to_owned()]);
    // As one, in the order it was written: an address can be written partly to
    // each, and its sign-in is only found in the whole.
    let line = format!("exec 2>&1; {line}");
    let out = runner.run_collecting(&["/bin/sh", "-c", &line], Some(worktree), NETWORK).map_err(
        |(error, mut secrets)| {
            let (clean, extra) = without_secrets_in_output_collecting(&error);
            secrets.merge_from(extra);
            (clean, secrets)
        },
    )?;
    if out.succeeded() {
        return Ok(None);
    }
    // Half an address does not show where its sign-in is, so of output that was
    // cut off only whole lines are repeated.
    let whole = |said: &str| match said.rfind('\n') {
        _ if !out.truncated => said.to_owned(),
        Some(end) => said[..=end].to_owned(),
        None => String::new(),
    };
    let said = format!("{}{}", whole(&out.stdout), whole(&out.stderr));
    let (said, secrets) = without_secrets_in_output_collecting(&said);
    Ok(Some((
        match out.code {
            Some(code) => format!("Prepare script failed (exit {code}):\n{}", said.trim()),
            None => "Prepare script did not finish in time".to_owned(),
        },
        secrets,
    )))
}

/// [`run_prepare_script`] unless `script` is blank. Returns what went wrong,
/// if only that it could not be run.
pub fn prepare_worktree(runner: &dyn HostRunner, script: &str, worktree: &str) -> Option<String> {
    if script.trim().is_empty() {
        return None;
    }
    run_prepare_script(runner, script, worktree)
        .unwrap_or_else(|error| Some(format!("The prepare script could not be run: {error}")))
}

/// A worktree to start on a machine, for a repository that may not be
/// there yet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StartHostWorktree {
    /// The repository's main checkout there, when one is known.
    pub repo: Option<String>,
    /// What `repo` was when it was accepted for this worktree, if it was looked
    /// at before. No worktree is made if it is anything else by then.
    pub accepted: Option<RepoProbe>,
    /// Otherwise, where the machine clones it from.
    pub origin: Option<String>,
    pub name: String,
    pub branch: Option<String>,
    pub use_existing_branch: bool,
    /// The branch a new one starts from, when not the remote's default.
    pub start_from: Option<String>,
    /// Run in the new worktree, through the login shell.
    pub prepare_script: Option<String>,
    /// Do not list the clone's worktrees after making this one: the caller
    /// lists them itself afterwards (for example once it has prepared it).
    pub skip_list: bool,
}

/// What [`start_worktree`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartedHostWorktree {
    /// The repository's main checkout there.
    pub repo: String,
    pub origin: Option<String>,
    /// How the repository came to be there, when it was not known.
    pub cloned: Option<Cloned>,
    pub created: CreatedHostWorktree,
    /// The repository's working copies, the new one among them. Only the
    /// new one if there is a `list_error`, so nothing is to be taken for gone
    /// because it is not here ([`HostListing::of_one_made`]).
    pub listed: HostListing,
    /// The machine could not list them. The worktree exists all the same.
    pub list_error: Option<String>,
    /// The prepare script failed. The worktree exists all the same.
    pub prepare_error: Option<String>,
}

fn dest_of(runner: &dyn HostRunner, origin: &str) -> Result<String, String> {
    let name = clone_name(origin).ok_or_else(|| {
        let origin = shown_address(origin);
        format!("{origin} is not an address the other machine could clone from")
    })?;
    Ok(clone_dest(&home_dir(runner)?, &name))
}

/// Prints where a clone at `$1` is or would be, links resolved. If none is
/// there, then also the first of the other paths that is a worktree of one that
/// was: its `.git` file names a place in that clone. One that is written from
/// where the worktree is, and leads nowhere, is taken for such a one.
const CLONE_PLACE_SCRIPT: &str = "\
place=$1
shift
real=$(cd -P -- \"${place%/*}\" 2>/dev/null && pwd -P) && real=${real%/}/${place##*/} || real=$place
if [ -e \"$place\" ]; then
  printf '1\\n%s\\n' \"$real\"
  exit 0
fi
printf '0\\n%s\\n' \"$real\"
for worktree; do
  [ -f \"$worktree/.git\" ] || continue
  line=
  IFS= read -r line < \"$worktree/.git\" || [ -n \"$line\" ] || exit 2
  dir=${line#gitdir: }
  case $dir in /*|?:*) ;; *) dir=$worktree/$dir ;; esac
  if [ -e \"$dir\" ]; then continue; fi
  case $dir in
    \"$place\"/.git/*|\"$real\"/.git/*|\"$worktree\"/*) printf '%s\\n' \"$worktree\"; exit 0 ;;
  esac
done";

/// Where [`ensure_checkout`] has its clone, and what making it would cut off.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClonePlace {
    pub path: String,
    /// Whether something already exists at `path`.
    pub exists: bool,
    /// A worktree of a clone that was there and is gone. A new clone's git would
    /// not know of it.
    pub orphan: Option<String>,
}

/// Look at where a machine would clone the repository at `origin`, before it
/// does. `worktrees` are the folders there that may be worktrees.
pub fn clone_place(
    runner: &dyn HostRunner,
    origin: &str,
    worktrees: &[&str],
) -> Result<ClonePlace, String> {
    let dest = dest_of(runner, origin)?;
    let mut ask = vec!["/bin/sh", "-c", CLONE_PLACE_SCRIPT, "_", &dest];
    ask.extend(worktrees);
    let out = runner.run(&ask, None, QUICK)?;
    if !out.succeeded() {
        return Err(format!("It could not be told which worktrees {dest} has: {}", out.reason()));
    }
    out.require_complete_utf8("pwd -P")?;
    let printed = out.stdout.strip_suffix('\n').unwrap_or(&out.stdout);
    let (exists, rest) = if let Some(rest) = printed.strip_prefix("1\n") {
        (true, rest)
    } else if let Some(rest) = printed.strip_prefix("0\n") {
        (false, rest)
    } else {
        return Err(format!("The host gave an unexpected answer about {dest}"));
    };
    // By what was given, as a path can have a line break in it.
    let orphan = (!exists)
        .then(|| {
            worktrees
                .iter()
                .find(|path| rest.strip_suffix(**path).is_some_and(|before| before.ends_with('\n')))
        })
        .flatten();
    let path = match orphan {
        Some(orphan) => {
            let before = &rest[..rest.len() - orphan.len()];
            before.strip_suffix('\n').unwrap_or(before)
        }
        None => rest,
    };
    Ok(ClonePlace {
        path: whole_drive(path),
        exists,
        orphan: orphan.map(|path| (*path).to_owned()),
    })
}

/// Have a machine clone the repository at `origin` under `~/tempest/repos`,
/// unless it has already. Returns its main checkout there.
pub fn ensure_checkout(
    runner: &dyn HostRunner,
    origin: Option<&str>,
) -> Result<(String, Cloned), String> {
    let origin =
        origin.ok_or("This repository has no remote for the other machine to clone from")?;
    let dest = dest_of(runner, origin)?;
    let cloned = ensure_clone(runner, origin, &dest)?;
    // As git names it, links resolved. A clone just made is told of even if the
    // machine is lost now: nobody else knows that Tempest made it.
    match physical(runner, &dest) {
        Ok(main) => Ok((main, cloned)),
        Err(_) if cloned == Cloned::New => Ok((dest, cloned)),
        Err(error) => Err(error),
    }
}

/// Make a worktree on a machine, first cloning the repository there
/// (under `~/tempest/repos`) if no checkout of it is known, then running
/// the prepare script in it. Once the worktree is there this does not fail,
/// even if the machine is lost: whoever asked would leave it behind, and
/// might make another.
pub fn start_worktree(
    runner: &dyn HostRunner,
    start: &StartHostWorktree,
) -> Result<StartedHostWorktree, String> {
    start_worktree_with(runner, start, |_, _| Ok(()))
}

/// Like [`start_worktree`], calling `before_add` right before `git worktree add`
/// with the resolved path of the worktree to be made and the commit a new branch
/// starts at (if any). If `before_add` returns an error, `git worktree add` is
/// not run.
pub fn start_worktree_with(
    runner: &dyn HostRunner,
    start: &StartHostWorktree,
    before_add: impl FnMut(&str, Option<&str>) -> Result<(), String>,
) -> Result<StartedHostWorktree, String> {
    let (repo, cloned) = match &start.repo {
        Some(repo) => (repo.clone(), None),
        None => {
            let (repo, cloned) = ensure_checkout(runner, start.origin.as_deref())?;
            (repo, Some(cloned))
        }
    };
    let probe = match &start.accepted {
        Some(accepted) => accepted.clone(),
        None => probe_main_checkout(runner, &repo)?,
    };
    let created = create_worktree_in(
        runner,
        &NewHostWorktree {
            repo: &repo,
            name: &start.name,
            branch: start.branch.as_deref(),
            use_existing_branch: start.use_existing_branch,
            start_from: start.start_from.as_deref(),
        },
        Some(&probe),
        before_add,
    )?;
    let made = Instant::now();
    let script = start.prepare_script.as_deref().unwrap_or_default();
    let prepare_error = prepare_worktree(runner, script, &created.path);
    let prepared = Instant::now();
    let (listed, list_error) = if start.skip_list {
        (HostListing::of_one_made(&created.path, made, prepared), None)
    } else {
        match list_worktrees(runner, &repo) {
            Ok(mut listed) => {
                listed.is_known(&created.path);
                (listed, None)
            }
            Err(error) => (HostListing::of_one_made(&created.path, made, prepared), Some(error)),
        }
    };
    Ok(StartedHostWorktree {
        repo,
        origin: probe.origin,
        cloned,
        created,
        listed,
        list_error,
        prepare_error,
    })
}

/// A machine whose git is an old one, as far as what Tempest asks or could ask for
/// that such a git does not know: it does what 2.25.1 was seen to do, and 2.30.2
/// but for `--no-relative`.
#[cfg(test)]
pub(crate) struct OldGit<'a> {
    runner: &'a dyn HostRunner,
    /// Has that git found first, also by a script.
    path: String,
    /// Has `cd` find another `.git` than the one in the folder it is run in.
    cdpath: String,
    /// What else `git rev-parse` prints back.
    unknown: &'static str,
}

#[cfg(test)]
impl<'a> OldGit<'a> {
    /// `home` is a scratch folder for its programs.
    pub(crate) fn new(runner: &'a dyn HostRunner, home: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;
        const GIT: &str = r#"#!/bin/sh
PATH=${PATH#*:}
case "$1 $2" in
rev-parse*)
  for arg; do
    shift
    case $arg in
    --path-format=* | "$UNKNOWN") printf '%s\n' "$arg" ;;
    *) set -- "$@" "$arg" ;;
    esac
  done ;;
'worktree list')
  for arg; do
    [ "$arg" != -z ] || { echo "Fehler: Unbekannter Schalter \`z'" >&2; exit 129; }
  done ;;
diff*)
  for arg; do
    [ "$arg" != --no-relative ] || { echo 'usage: git diff [<options>]' >&2; exit 129; }
  done ;;
'check-attr --source') echo "error: unknown option \`source'" >&2; exit 129 ;;
esac
exec git "$@"
"#;
        let bin = format!("{home}/old-git");
        std::fs::create_dir_all(format!("{bin}/.git")).unwrap();
        let git = format!("{bin}/git");
        std::fs::write(&git, GIT).unwrap();
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("PATH={bin}:{}", std::env::var("PATH").unwrap());
        OldGit {
            runner,
            path,
            cdpath: format!("CDPATH={bin}"),
            unknown: "UNKNOWN=--path-format=absolute",
        }
    }

    /// One before 2.5.
    pub(crate) fn without_worktrees(runner: &'a dyn HostRunner, home: &str) -> Self {
        OldGit { unknown: "UNKNOWN=--git-common-dir", ..Self::new(runner, home) }
    }
}

#[cfg(test)]
impl HostRunner for OldGit<'_> {
    fn run(&self, argv: &[&str], cwd: Option<&str>, within: Duration) -> Result<RunOutput, String> {
        let env = ["env", &self.path, &self.cdpath, self.unknown];
        self.runner.run(&[&env, argv].concat(), cwd, within)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// The machine's home is a scratch directory.
    struct Scratch {
        home: String,
    }

    impl HostRunner for Scratch {
        fn run(
            &self,
            argv: &[&str],
            cwd: Option<&str>,
            _within: Duration,
        ) -> Result<RunOutput, String> {
            let (program, arguments) = argv.split_first().ok_or("Nothing to run")?;
            let mut command = std::process::Command::new(program);
            command
                .args(arguments)
                .env("HOME", &self.home)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .stdin(std::process::Stdio::null());
            if let Some(cwd) = cwd {
                command.current_dir(cwd);
            }
            let out = command.output().map_err(|error| error.to_string())?;
            let stdout_lossy = std::str::from_utf8(&out.stdout).is_err();
            Ok(RunOutput {
                code: out.status.code(),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                truncated: false,
                stdout_lossy,
            })
        }
    }

    fn sh(runner: &Scratch, cwd: &str, line: &str) {
        let out = runner.run(&["/bin/sh", "-c", line], Some(cwd), QUICK).unwrap();
        assert!(out.succeeded(), "{line}: {}", out.reason());
    }

    /// A scratch home with a bare "remote" holding one commit on `main`
    /// and a branch `topic` that only the remote has.
    #[test]
    fn a_worktree_is_made_at_an_exact_commit_once_the_clone_has_it() {
        let (dir, runner, remote) = fixture();
        let home = runner.home.clone();
        sh(&runner, &home, &format!("git clone -q {remote} clone"));
        let clone = format!("{home}/clone");
        // A commit pushed after the clone was made: fetched when asked for.
        sh(
            &runner,
            &format!("{home}/seed"),
            &format!(
                "echo two > b.txt && git add b.txt && git commit -q -m two && git push -q {remote} main"
            ),
        );
        let pushed = runner
            .run(&["git", "rev-parse", "HEAD"], Some(&format!("{home}/seed")), QUICK)
            .unwrap()
            .stdout
            .trim()
            .to_owned();
        assert_eq!(ensure_commit(&runner, &clone, &pushed), Ok(true));
        let made = create_worktree_at_commit(&runner, &clone, "c1", "run-c1", &pushed).unwrap();
        assert!(Path::new(&made.path).join("b.txt").exists());
        assert_eq!(made.base.as_deref(), Some(pushed.as_str()));
        let head = runner.run(&["git", "rev-parse", "HEAD"], Some(&made.path), QUICK).unwrap();
        assert_eq!(head.stdout.trim(), pushed);

        // A commit that was never pushed is not there, fetch or not.
        sh(
            &runner,
            &format!("{home}/seed"),
            "echo three > c.txt && git add c.txt && git commit -q -m three",
        );
        let local_only = runner
            .run(&["git", "rev-parse", "HEAD"], Some(&format!("{home}/seed")), QUICK)
            .unwrap()
            .stdout
            .trim()
            .to_owned();
        assert_eq!(ensure_commit(&runner, &clone, &local_only), Ok(false));
        assert!(ensure_commit(&runner, &clone, "--upload-pack=evil").is_err());

        // The name and branch of that worktree are taken now.
        let taken = taken_names(&runner, &clone).unwrap();
        assert_eq!(taken.worktrees, vec!["c1".to_owned()]);
        assert!(taken.branches.contains(&"run-c1".to_owned()), "{:?}", taken.branches);

        // A tag of a branch's name does not hide the branch.
        sh(&runner, &clone, "git branch wip && git tag wip && git branch wip.LOCK/old");
        let taken = taken_names(&runner, &clone).unwrap();
        for branch in ["wip", "wip.LOCK/old", "run-c1"] {
            assert!(taken.branches.contains(&branch.to_owned()), "{branch}: {:?}", taken.branches);
        }
        assert!(!taken.branches.iter().any(|b| b.starts_with("heads/")), "{:?}", taken.branches);

        // A clone whose only remote is not called origin fetches from it.
        sh(&runner, &home, &format!("git clone -q -o upstream {remote} other"));
        let other = format!("{home}/other");
        assert_eq!(taken_names(&runner, &other).unwrap().worktrees, Vec::<String>::new());
        sh(&runner, &format!("{home}/seed"), &format!("git push -q {remote} main"));
        assert_eq!(ensure_commit(&runner, &other, &local_only), Ok(true));

        // What the worktree changed since its base: an edit, and a new file
        // (while build outputs, packages, and lockfiles are excluded).
        assert_eq!(changes_since(&runner, &made.path, &pushed).unwrap(), ChangesSince::default());
        sh(
            &runner,
            &made.path,
            "mkdir -p node_modules/pkg dist && printf 'noise\\n' > node_modules/pkg/index.js && printf 'bundle\\n' > dist/app.js && printf 'lock\\n' > package-lock.json && printf 'one\\nmore\\n' > a.txt && printf 'x\\ny\\nz' > new.txt",
        );
        // Write a 200 KiB untracked file with a trailing NUL byte so late-NUL
        // binary files are verified not to inflate line counts (only counted in files_changed).
        let mut late_nul = b"x\n".repeat(102_400);
        late_nul.push(0);
        std::fs::write(format!("{}/late_nul.dat", made.path), &late_nul).unwrap();
        let changed = changes_since(&runner, &made.path, &pushed).unwrap();
        assert_eq!(
            changed.stats,
            crate::vcs::DiffStats { additions: 4, deletions: 0, files_changed: 3 }
        );
        assert!(changed.changed_files.contains(&"a.txt".to_owned()));
        assert!(changed.changed_files.contains(&"new.txt".to_owned()));
        assert!(changed.changed_files.contains(&"package-lock.json".to_owned()));
        assert!(changed.uncommitted);
        // So says an older git, and one that is set up to leave out what is not
        // in the folder it is run in.
        let old = OldGit::new(&runner, &home);
        assert_eq!(changes_since(&old, &made.path, &pushed).as_ref(), Ok(&changed));
        sh(&runner, &made.path, "git config diff.relative true");
        assert_eq!(changes_since(&runner, &made.path, &pushed).as_ref(), Ok(&changed));

        // Verify staged deletion + untracked replacement at the same path AND
        // retiring a `linguist-generated` file together with its `.gitattributes` rule.
        sh(
            &runner,
            &format!("{home}/seed"),
            "printf 'retired.ts linguist-generated\\n' > .gitattributes && printf 'g1\\ng2\\ng3\\n' > retired.ts && git add .gitattributes retired.ts && git commit -q -m 'add generated' && git push -q ../remote.git main",
        );
        let gen_base = runner
            .run(&["git", "rev-parse", "HEAD"], Some(&format!("{home}/seed")), QUICK)
            .unwrap()
            .stdout
            .trim()
            .to_owned();
        assert_eq!(ensure_commit(&runner, &clone, &gen_base), Ok(true));
        let made2 = create_worktree_at_commit(&runner, &clone, "c2", "run-c2", &gen_base).unwrap();
        sh(
            &runner,
            &made2.path,
            "git rm -q retired.ts .gitattributes && git commit -q -m 'retire' && git rm -q a.txt && printf 'r1\\nr2\\n' > a.txt",
        );
        let changed2 = changes_since(&runner, &made2.path, &gen_base).unwrap();
        // `.gitattributes` (-1 deletion), `a.txt` (-1 old deletion, +2 new untracked lines, 1 file);
        // `retired.ts` (-3 deletions) is excluded by the rule at the base.
        assert_eq!(
            changed2.stats,
            crate::vcs::DiffStats { additions: 2, deletions: 2, files_changed: 2 }
        );
        assert_eq!(changes_since(&old, &made2.path, &gen_base).as_ref(), Ok(&changed2));
        drop(dir);
    }

    #[test]
    fn create_worktree_at_commit_checked_stops_if_the_clone_was_replaced() {
        let (_dir, runner, remote) = fixture();
        let home = home_dir(&runner).unwrap();
        sh(&runner, &home, &format!("git clone -q {remote} app"));
        sh(&runner, &home, &format!("git clone -q {remote} fork"));
        sh(&runner, &format!("{home}/app"), "git remote set-url origin git@forge.test:team/App");
        sh(
            &runner,
            &format!("{home}/fork"),
            "git remote set-url origin git@forge.test:someone/App",
        );
        let commit = head_commit(&runner, &format!("{home}/app")).unwrap();
        let current = format!("{home}/current");
        let lead_to = |project: &str| {
            let _ = std::fs::remove_file(&current);
            std::os::unix::fs::symlink(format!("{home}/{project}"), &current).unwrap();
        };

        lead_to("app");
        let accepted = probe_main_checkout(&runner, &current).unwrap();

        // 1. Replaced by a fork that shares the base commit.
        lead_to("fork");
        let error = create_worktree_at_commit_checked(
            &runner, &current, &accepted, "c1", "run-c1", &commit,
        )
        .unwrap_err();
        assert!(error.starts_with(&format!("{current} was replaced")), "{error}");
        assert_eq!(ref_exists(&runner, &format!("{home}/fork"), "refs/heads/run-c1"), Ok(false));
        assert!(!std::path::Path::new(&worktree_dest(&home, &current, "c1")).exists());
        let parent_dir = std::path::Path::new(&worktree_dest(&home, &current, "c1"))
            .parent()
            .unwrap()
            .to_path_buf();
        assert!(!parent_dir.exists(), "refused checkout should not create parent dir");

        // 2. Same folder, but its remote was changed to a fork.
        lead_to("app");
        sh(&runner, &format!("{home}/app"), "git remote set-url origin git@forge.test:someone/App");
        let error = create_worktree_at_commit_checked(
            &runner, &current, &accepted, "c1", "run-c1", &commit,
        )
        .unwrap_err();
        assert!(error.starts_with(&format!("{current} was replaced")), "{error}");
        assert_eq!(ref_exists(&runner, &format!("{home}/app"), "refs/heads/run-c1"), Ok(false));

        // 3. Restored to the accepted remote: succeeds.
        sh(&runner, &format!("{home}/app"), "git remote set-url origin git@forge.test:team/App");
        let made = create_worktree_at_commit_checked(
            &runner, &current, &accepted, "c1", "run-c1", &commit,
        )
        .unwrap();
        assert_eq!(made.branch, "run-c1");
        assert_eq!(head_commit(&runner, &made.path), Ok(commit));

        // 4. Sign-ins in the clone's path are hidden in the replacement error.
        let secret_link = format!("{home}/me:s3cret@forge.test");
        std::os::unix::fs::symlink(format!("{home}/app"), &secret_link).unwrap();
        let accepted_secret = probe_main_checkout(&runner, &secret_link).unwrap();
        std::fs::remove_file(&secret_link).unwrap();
        std::os::unix::fs::symlink(format!("{home}/fork"), &secret_link).unwrap();
        let error = create_worktree_at_commit_checked(
            &runner,
            &secret_link,
            &accepted_secret,
            "c2",
            "run-c2",
            &made.base.unwrap(),
        )
        .unwrap_err();
        assert!(error.contains("was replaced"), "{error}");
        assert!(!error.contains("s3cret"), "{error}");

        // 5. `probe_main_checkout` hides path sign-ins on plain folders, and
        //    `probe_main_checkout_if_present` tells missing from inaccessible.
        let secret_plain = format!("{home}/me:orchid@forge.test/plain");
        std::fs::create_dir_all(&secret_plain).unwrap();
        let plain_err = probe_main_checkout(&runner, &secret_plain).unwrap_err();
        assert!(plain_err.contains("is not a Git repository's main checkout"), "{plain_err}");
        assert!(!plain_err.contains("orchid"), "{plain_err}");
        assert_eq!(
            probe_main_checkout_if_present(&runner, &format!("{home}/no-such-dir")),
            Ok(None)
        );

        use std::os::unix::fs::PermissionsExt;
        let locked = format!("{home}/locked");
        let hidden = format!("{locked}/app");
        std::fs::create_dir_all(&hidden).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let denied = probe_main_checkout_if_present(&runner, &hidden);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(denied.is_err(), "unsearchable parent must not be reported as missing: {denied:?}");
    }

    /// A name can really have U+FFFD in it, the character that stands for bytes
    /// that are not UTF-8.
    #[test]
    fn a_change_to_a_file_with_the_replacement_character_in_its_name_is_counted_as_any_other() {
        let (dir, runner, _) = fixture();
        let home = runner.home.clone();
        let repo = format!("{home}/seed");
        let commit = |line: &str| {
            sh(&runner, &repo, &format!("{line} && git commit -q -m next"));
            git_ok(&runner, &repo, &["rev-parse", "HEAD"], QUICK).unwrap().trim().to_owned()
        };
        let old = OldGit::new(&runner, &home);
        let changed = |base: &str| {
            let changed = changes_since(&runner, &repo, base).unwrap();
            assert_eq!(changes_since(&old, &repo, base).as_ref(), Ok(&changed));
            let stats = changed.stats;
            (stats.files_changed, stats.additions, stats.deletions, changed.changed_files)
        };
        let names = |names: &[&str]| names.iter().map(|&name| name.to_owned()).collect::<Vec<_>>();

        // A generated file deleted together with its rule, which is one line.
        let base = commit(
            "echo 'retired*.ts linguist-generated' > .gitattributes \
             && printf '1\\n2\\n3\\n' > 'retired\u{fffd}.ts' && git add .",
        );
        let retired = commit("git rm -q .gitattributes 'retired\u{fffd}.ts'");
        assert_eq!(changed(&base), (1, 0, 1, names(&[".gitattributes", "retired\u{fffd}.ts"])));

        // New ones, of which one is generated and one is not.
        sh(&runner, &repo, "echo 'made*.ts linguist-generated' > .git/info/attributes");
        sh(&runner, &repo, "echo 1 > 'made\u{fffd}.ts' && printf '1\\n2\\n' > 'new\u{fffd}.ts'");
        let new = names(&["made\u{fffd}.ts", "new\u{fffd}.ts"]);
        assert_eq!(changed(&retired), (1, 2, 0, new.clone()));

        // Beside one whose name is not UTF-8, which looks like the generated one once
        // decoded: that is counted, but its name cannot be told. Not every filesystem
        // has such names, so it is only ever in the index.
        let base = commit(
            "id=$(git hash-object -w a.txt) \
             && printf '100644 %s\\tmade\\377.ts\\n' \"$id\" | git update-index --index-info",
        );
        let none = "0".repeat(40);
        commit(&format!("printf '0 {none}\\tmade\\377.ts\\n' | git update-index --index-info"));
        assert_eq!(changed(&base), (2, 2, 1, new));
        drop(dir);
    }

    fn copy_dir_all(src: &Path, dst: &Path) {
        std::fs::create_dir_all(dst).unwrap();
        for entry in std::fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let kind = match entry.file_type() {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                kind => kind.unwrap(),
            };
            let target = dst.join(entry.file_name());
            if kind.is_symlink() {
                if let Ok(link) = std::fs::read_link(entry.path()) {
                    #[cfg(unix)]
                    let _ = std::os::unix::fs::symlink(link, &target);
                }
            } else if kind.is_dir() {
                copy_dir_all(&entry.path(), &target);
            } else {
                match std::fs::copy(entry.path(), target) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    copied => {
                        copied.unwrap();
                    }
                }
            }
        }
    }

    fn fixture() -> (tempfile::TempDir, Scratch, String) {
        static TEMPLATE: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        let src = TEMPLATE
            .get_or_init(|| {
                let dir = tempfile::tempdir().unwrap();
                let home =
                    std::fs::canonicalize(dir.path()).unwrap().to_string_lossy().into_owned();
                let runner = Scratch { home: home.clone() };
                sh(
                    &runner,
                    &home,
                    "git init -q -b main seed && cd seed && git config gc.auto 0 \
                     && git config maintenance.auto false && git config core.fsmonitor false \
                     && echo one > a.txt && git add a.txt && git commit -q -m one \
                     && git branch topic && git init -q --bare -b main ../remote.git \
                     && git -C ../remote.git config gc.auto 0 \
                     && git -C ../remote.git config maintenance.auto false \
                     && git push -q ../remote.git main topic",
                );
                dir
            })
            .path();
        let dir = tempfile::tempdir().unwrap();
        copy_dir_all(src, dir.path());
        let home = std::fs::canonicalize(dir.path()).unwrap().to_string_lossy().into_owned();
        let runner = Scratch { home: home.clone() };
        let remote = format!("{home}/remote.git");
        (dir, runner, remote)
    }

    #[test]
    fn remotes_addresses_are_compared_whatever_their_form() {
        for url in [
            "git@github.com:Owner/app.git",
            "ssh://git@github.com/Owner/app",
            "https://github.com/Owner/app.git",
            "https://user@GitHub.com:443/Owner/app/",
        ] {
            assert_eq!(normalize_remote_url(url).as_deref(), Some("github.com/Owner/app"), "{url}");
        }
        assert!(same_remote("git@github.com:owner/app.git", "https://github.com/Owner/App"));
        assert!(!same_remote("git@github.com:owner/app.git", "git@github.com:owner/other.git"));
        // A path on the machine names nothing another machine can reach.
        assert_eq!(normalize_remote_url("/srv/git/app.git"), None);
        assert_eq!(normalize_remote_url("file:///srv/git/app.git"), None);
        assert!(!same_remote("/srv/git/app.git", "/srv/git/app.git"));
        assert_eq!(clone_name("git@github.com:owner/my.app.git").as_deref(), Some("my.app"));
        assert_eq!(clone_name("/srv/app"), None);
    }

    #[test]
    fn capitals_in_a_path_count_unless_the_server_is_known_to_ignore_them() {
        for host in [
            "github.com",
            "ssh.github.com",
            "GitLab.com",
            "bitbucket.org",
            "acme.ghe.com",
            "github.com.",
        ] {
            let (a, b) = (format!("git@{host}:team/App.git"), format!("https://{host}/Team/app"));
            assert!(same_remote(&a, &b), "{host}");
            assert_eq!(RemoteId::of(&a), RemoteId::of(&b), "{host}");
        }
        // Names that only look like those are other servers.
        for host in ["forge.test", "github.com.forge.test", "notgithub.com", "ghe.com", "[::1]"] {
            let (a, b) = (format!("ssh://git@{host}/team/App"), format!("https://{host}/team/app"));
            assert!(!same_remote(&a, &b), "{host}");
            assert_ne!(RemoteId::of(&a), RemoteId::of(&b), "{host}");
            assert!(same_remote(&a, &format!("https://{host}:8443/team/App.git")), "{host}");
        }
        // The server's own name is the same in any capitals everywhere.
        assert!(same_remote("git@Forge.test:team/App", "git@forge.TEST:team/App"));
    }

    #[test]
    fn a_remote_s_id_from_before_capitals_counted_is_worth_asking_about() {
        // What was saved of `team/App`, in small letters then.
        let old = RemoteId(hex::encode(Sha256::digest(b"forge.test/team/app")));
        assert!(old.may_be_of("git@forge.test:team/App"));
        assert!(!old.may_be_of("git@forge.test:team/Other"));
        // One with capitals was saved since they count.
        let new = RemoteId::of("git@forge.test:team/App").expect("a remote");
        assert!(!new.may_be_of("git@forge.test:team/app"));
        assert!(!new.may_be_of("/srv/git/team/App"));
        let small = RemoteId::of("git@forge.test:team/app").expect("a remote");
        assert!(old.may_be(&small) && old.may_be(&new));
        assert!(!small.may_be(&new) && !small.may_be(&old));
        // Where they do not count, ids are what they were.
        let github = RemoteId(hex::encode(Sha256::digest(b"github.com/team/app")));
        assert_eq!(RemoteId::of("git@github.com:Team/App"), Some(github));
    }

    #[test]
    fn a_clone_saved_before_capitals_counted_is_used_only_for_its_own_repository() {
        let (_dir, runner, _) = fixture();
        let home = home_dir(&runner).unwrap();
        let clone = format!("{home}/clone");
        sh(&runner, &home, "git init -q clone && git -C clone remote add origin x");
        let now_at = |url: &str| {
            sh(&runner, &clone, &format!("git remote set-url origin {url}"));
        };
        let (big, small) = ("git@forge.test:team/App.git", "git@forge.test:team/app.git");
        let old = RemoteId(hex::encode(Sha256::digest(b"forge.test/team/app")));
        let kept = HostRepo {
            machine: "box".into(),
            path: clone.clone(),
            name: "clone".into(),
            local_repo: None,
            origin: Some(old),
            managed: true,
        };
        let mut folders = HostFolders::default();
        folders.add_repo(kept.clone());
        let used = |folders: &HostFolders, origin: &str| {
            clone_to_use(&runner, folders, "box", "/here", Some(origin)).unwrap().is_some()
        };
        now_at(big);
        assert!(used(&folders, big) && !used(&folders, small));
        // Nor is it when Tempest chooses it, linked or not.
        assert!(probe_same_clone(&runner, &kept, Some(big)).is_ok());
        assert!(probe_same_clone(&runner, &kept, Some(small)).is_err());
        // Another remote here says nothing against one that did not change.
        assert!(probe_same_clone(&runner, &kept, Some("git@forge.test:me/fork")).is_ok());
        now_at(small);
        assert!(probe_same_clone(&runner, &kept, Some(big)).is_err());
        // It is still the one Tempest made, and known exactly once it is seen.
        now_at(big);
        folders.add_repo(HostRepo { origin: RemoteId::of(big), managed: false, ..kept.clone() });
        let there = folders.repo_at("box", &clone).unwrap();
        assert!(there.managed && there.origin == RemoteId::of(big));
        assert!(used(&folders, big) && !used(&folders, small));
        // One that is gone is left to the caller.
        let mut gone = HostFolders::default();
        gone.add_repo(HostRepo { path: format!("{home}/gone"), ..kept });
        assert!(used(&gone, big));
    }

    #[test]
    fn errors_checking_a_clone_hide_secrets_from_its_path_and_git_output() {
        struct Scripted<F>(F);
        impl<F> HostRunner for Scripted<F>
        where
            F: Fn(&[&str]) -> Result<RunOutput, String>,
        {
            fn run(
                &self,
                argv: &[&str],
                _cwd: Option<&str>,
                _within: Duration,
            ) -> Result<RunOutput, String> {
                (self.0)(argv)
            }
        }
        fn scripted<F: Fn(&[&str]) -> Result<RunOutput, String>>(f: F) -> Scripted<F> {
            Scripted(f)
        }

        let timed_out = scripted(|_| Ok(RunOutput { code: None, ..Default::default() }));
        assert_eq!(
            is_free(&timed_out, "/srv/app").unwrap_err(),
            "The host could not say whether there is something at /srv/app"
        );
        for path in [
            "/srv/archive/https://build:s3cret@forge.test/app",
            "/srv/archive/https:/build:s3cret@forge.test/app",
            "/srv/archive/build:s3cret@forge.test/app",
            "/srv/archive/https://forge.test/my team/app?token=s3cret",
            r"/srv/archive/https:\/\/build:s3cret@forge.test\/app",
            r"/srv/archive/https:\u002f\u002fbuild:s3cret\u0040forge.test\u002fapp",
            "/srv/archive/http\x1b[0ms:/build:s3cret@forge.test/app",
            "/srv/archive/https:\r//build:s3cret@forge.test/app",
            "/srv/archive/PASSWORD=s3cret/app",
        ] {
            let err = is_free(&timed_out, path).unwrap_err();
            assert!(
                err.starts_with("The host could not say whether there is something at "),
                "{path:?} -> {err:?}"
            );
            for secret in ["build", "s3cret", "\n", "\r", "\x1b"] {
                assert!(!err.contains(secret), "{path:?} leaked {secret:?} in {err:?}");
            }
        }

        // Runner errors from `is_free`, `remote_of_clone`, and `probe_repo` also
        // hide JSON-escaped addresses and secrets carried in the path itself.
        let json_runner_err = scripted(|_| {
            Err(r#"transport error: {"url":"https:\/\/alice:s3cret@forge.test/team/App"}"#
                .to_owned())
        });
        for err in [
            is_free(&json_runner_err, "/srv/app").unwrap_err(),
            remote_of_clone(&json_runner_err, "/srv/app").unwrap_err(),
            probe_repo(&json_runner_err, "/srv/app").unwrap_err(),
        ] {
            assert_eq!(err, r#"transport error: {"url":"https://…@forge.test/team/App"}"#);
        }

        let echoed_path_err = scripted(|_| {
            Err("stat /srv/archive/https://forge.test/my team/app?s3cret: timed out".to_owned())
        });
        let err = is_free(&echoed_path_err, "/srv/archive/https://forge.test/my team/app?s3cret")
            .unwrap_err();
        assert!(!err.contains("s3cret"), "{err}");

        // End-to-end through `clone_to_use` for a clone saved before capitals counted.
        let big = "git@forge.test:team/App.git";
        let old = RemoteId(hex::encode(Sha256::digest(b"forge.test/team/app")));
        let make_folders = |path: &str| {
            let mut folders = HostFolders::default();
            folders.add_repo(HostRepo {
                machine: "box".into(),
                path: path.into(),
                name: "clone".into(),
                local_repo: None,
                origin: Some(old.clone()),
                managed: true,
            });
            folders
        };

        let secret_path = "/srv/archive/https://build:s3cret@forge.test/app";
        let err = clone_to_use(&timed_out, &make_folders(secret_path), "box", "/here", Some(big))
            .unwrap_err();
        assert!(!err.contains("build") && !err.contains("s3cret"), "{err}");

        for stderr in [
            r#"{"url":"https:\/\/alice:s3cret@forge.test/team/App"}"#,
            r#"{"url":"https:\u002f\u002falice:s3cret@forge.test/team/App"}"#,
            "fatal: https:\x1b[31m//alice:s3cret@forge.test/team/App",
            "fatal: https:\r//alice:s3cret@forge.test/team/App",
        ] {
            let git_fails = scripted(move |argv| {
                if argv.contains(&DEST_STATE_SCRIPT) {
                    Ok(RunOutput { code: Some(0), ..Default::default() })
                } else {
                    Ok(RunOutput {
                        code: Some(128),
                        stderr: stderr.to_owned(),
                        ..Default::default()
                    })
                }
            });
            let err =
                clone_to_use(&git_fails, &make_folders("/srv/app"), "box", "/here", Some(big))
                    .unwrap_err();
            assert!(!err.contains("alice") && !err.contains("s3cret"), "{stderr:?} -> {err:?}");
            assert!(err.contains("forge.test/team/App"), "{stderr:?} -> {err:?}");
        }

        // Scheme-less sign-in in the clone's path echoed by Git stays hidden too.
        let schemeless_clone = "/srv/archive/build:s3cret@forge.test/app";
        let git_echoes_path = scripted(|argv| {
            if argv.contains(&DEST_STATE_SCRIPT) {
                Ok(RunOutput { code: Some(0), ..Default::default() })
            } else {
                Ok(RunOutput {
                    code: Some(128),
                    stderr:
                        "fatal: not a git repository: '/real/archive/build:s3cret@forge.test/app'"
                            .to_owned(),
                    ..Default::default()
                })
            }
        });
        let err = clone_to_use(
            &git_echoes_path,
            &make_folders(schemeless_clone),
            "box",
            "/here",
            Some(big),
        )
        .unwrap_err();
        assert!(!err.contains("build") && !err.contains("s3cret"), "{err}");

        // F1 / F6: a query without `=` after a space in the clone path stays
        // hidden even after `reason()` masks an earlier sign-in or Git resolves a symlink.
        let spaced_query_clone = "/srv/https://alice:pw@forge.test/my team/app?orchid";
        let git_echoes_spaced = scripted(|_| {
            Ok(RunOutput {
                code: Some(128),
                stderr: format!("fatal: not a git repository: '{spaced_query_clone}'"),
                ..Default::default()
            })
        });
        let err = remote_of_clone(&git_echoes_spaced, spaced_query_clone).unwrap_err();
        for secret in ["alice", "pw", "orchid"] {
            assert!(!err.contains(secret), "{err}");
        }
        let resolved_query_clone = "/srv/link/https:/forge.test/my team/app?orchid-7429";
        let git_echoes_resolved = scripted(|_| {
            Ok(RunOutput {
                code: Some(128),
                stderr: "fatal: detected dubious ownership in repository at '/real/https:/forge.test/my team/app?orchid-7429'".to_owned(),
                ..Default::default()
            })
        });
        let err = probe_repo(&git_echoes_resolved, resolved_query_clone).unwrap_err();
        assert!(!err.contains("orchid-7429"), "{err}");

        // F2 / F5: a password assignment in the path also masks bare repeats in the runner error.
        let repeated_pw_err =
            scripted(|_| Err("stat /srv/PASSWORD=orchid-7391\nrejected orchid-7391".to_owned()));
        let err = is_free(&repeated_pw_err, "/srv/PASSWORD=orchid-7391").unwrap_err();
        assert!(!err.contains("orchid-7391"), "{err}");

        // F3 / F7: a JSON-escaped scheme-less sign-in in the runner error hides both user and pass.
        let json_schemeless_err =
            scripted(
                |_| Err(r#"{"path":"/srv/build:orchid-7429\u0040forge.test/app"}"#.to_owned()),
            );
        let err =
            is_free(&json_schemeless_err, "/srv/build:orchid-7429@forge.test/app").unwrap_err();
        assert!(!err.contains("build") && !err.contains("orchid-7429"), "{err}");
        let err = is_free(&timed_out, r"/srv/build:orchid-7429\u0040forge.test/app").unwrap_err();
        assert!(!err.contains("build") && !err.contains("orchid-7429"), "{err}");

        // F4: a long parent directory (>120 chars) does not disable secret assignment redaction.
        let long_parent = format!("/{}/PASSWORD=orchid-7429/app", "a".repeat(120));
        let err = is_free(&timed_out, &long_parent).unwrap_err();
        assert!(!err.contains("orchid-7429"), "{err}");
        let long_parent_win = format!("C:\\{}\\PASSWORD=orchid-7429\\app", "a".repeat(120));
        let err = is_free(&timed_out, &long_parent_win).unwrap_err();
        assert!(!err.contains("orchid-7429"), "{err}");
        let long_parent_err =
            scripted(|_| Err(format!("stat {long_parent}\nrejected orchid-7429")));
        let err = is_free(&long_parent_err, &long_parent).unwrap_err();
        assert!(!err.contains("orchid-7429"), "{err}");

        // A literal backslash inside a Unix password stays part of the sign-in
        // in both `worktree_dest` and `is_free` timeout errors.
        let unix_backslash = r"/srv/https:/me:p\ss@host/app";
        let dest = worktree_dest("/h", unix_backslash, "fix");
        assert_eq!(dest, "/h/tempest/worktrees/host-app/fix");
        assert_eq!(
            is_free(&timed_out, unix_backslash).unwrap_err(),
            "The host could not say whether there is something at /srv/https:/host/app"
        );
        let unix_schemeless_backslash = r"/srv/build:orchid\west@forge.test/app";
        assert_eq!(
            worktree_dest("/h", unix_schemeless_backslash, "fix"),
            "/h/tempest/worktrees/forge.test-app/fix"
        );
        assert_eq!(
            is_free(&timed_out, unix_schemeless_backslash).unwrap_err(),
            "The host could not say whether there is something at /srv/forge.test/app"
        );

        // A sign-in whose password also appears in a labeled assignment in the
        // same path hides the entire sign-in and any bare repeat.
        let shared_pw_path = "/srv/alice:orchid-7429!west@forge/app/PASSWORD=orchid-7429";
        let shared_pw_err =
            scripted(|_| Err(format!("stat {shared_pw_path}\nrejected orchid-7429")));
        let err = is_free(&shared_pw_err, shared_pw_path).unwrap_err();
        for secret in ["alice", "orchid-7429", "!west"] {
            assert!(!err.contains(secret), "{err}");
        }
        let shared_pw_ansi_err = scripted(|_| {
            Err("stat /real/alice:orchid-\x1b[31m7429!west@forge/app/PASSWORD=orchid-7429\nrejected orchid-7429".to_owned())
        });
        let err = is_free(&shared_pw_ansi_err, shared_pw_path).unwrap_err();
        for secret in ["alice", "orchid-7429", "!west"] {
            assert!(!err.contains(secret), "{err}");
        }

        // Carriage-return-split bare path password and overlapping shorter/longer passwords.
        let cr_bare_err = scripted(|_| Err("rejected orchid-\r7429".to_owned()));
        let err = is_free(&cr_bare_err, "/srv/PASSWORD=orchid-7429").unwrap_err();
        assert!(!err.contains("orchid") && !err.contains("7429"), "{err}");

        let overlap_pw_err =
            scripted(|_| Err("PASSWORD=orchid-7429\nrejected orchid-7429-west".to_owned()));
        let err = is_free(&overlap_pw_err, "/srv/PASSWORD=orchid-7429-west").unwrap_err();
        assert!(!err.contains("orchid-7429") && !err.contains("west"), "{err}");

        // Backslash directly before `PASSWORD=` on Unix or forward-slash UNC paths,
        // and `PASSWORD=` inside a Unix backslash sign-in.
        for path in [
            r"/srv/archive\PASSWORD=orchid-7429/app",
            r"//server/share/cache\PASSWORD=orchid-7429/app",
            r"/srv/build:orchid\PASSWORD=orchid-7429@forge.test/app",
        ] {
            let err = is_free(&timed_out, path).unwrap_err();
            for secret in ["build", "orchid", "7429"] {
                assert!(!err.contains(secret), "{path:?} -> {err:?}");
            }
        }

        // A folder sign-in whose suffix matches an unrelated remote URL sign-in
        // keeps `@` so the full remote URL credential is still hidden.
        let dev_url_err =
            scripted(|_| Err("failed https://alice:private-dev@mirror.test/app".to_owned()));
        let err = is_free(&dev_url_err, "/srv/dev@forge/app").unwrap_err();
        assert_eq!(err, "failed https://…@mirror.test/app");

        let robot_url_err =
            scripted(|_| Err("fetch failed: https://citrusrobot@mirror.test/app".to_owned()));
        let err = is_free(&robot_url_err, "/srv/robot@forge/app").unwrap_err();
        assert_eq!(err, "fetch failed: https://…@mirror.test/app");

        // Long parent + backslash inside password, and `@` inside an assigned password.
        let long_bs_pw = format!("/{}/PASSWORD=orchid\\7429west/app", "a".repeat(120));
        let err = is_free(&timed_out, &long_bs_pw).unwrap_err();
        assert!(!err.contains("orchid") && !err.contains("7429west"), "{err}");
        let long_bs_bare = scripted(|_| Err(r"rejected orchid\7429west".to_owned()));
        let err = is_free(&long_bs_bare, &long_bs_pw).unwrap_err();
        assert!(!err.contains("orchid") && !err.contains("7429west"), "{err}");

        let long_at_pw = format!("/{}/PASSWORD=orchid@private-west/app", "a".repeat(121));
        let err = is_free(&timed_out, &long_at_pw).unwrap_err();
        assert!(!err.contains("orchid") && !err.contains("private-west"), "{err}");

        // A `PASSWORD=tag@forge` path segment does not strip `PASSWORD=` from a runner error.
        let pw_at_err =
            scripted(|_| Err("PASSWORD=dev@marigold-5102\nrejected dev@marigold-5102".to_owned()));
        let err = is_free(&pw_at_err, "/srv/PASSWORD=dev@forge/app").unwrap_err();
        assert!(!err.contains("marigold-5102") && !err.contains("dev@"), "{err}");

        // An OSC sequence splitting a path query is still hidden after formatting is stripped.
        let osc_query_err = scripted(|_| Err("rejected ?q=ma\x1b]0;git\x07ple".to_owned()));
        let err = is_free(&osc_query_err, "/srv/app?q=maple").unwrap_err();
        assert!(!err.contains("maple"), "{err}");

        // A token query on the same folder segment does not disable sign-in extraction.
        let query_and_signin = "/srv/deploy:hunter22@forge?access_token=abc123/app";
        let signin_only_err =
            scripted(|_| Err("Permission denied for deploy:hunter22@forge".to_owned()));
        let err = is_free(&signin_only_err, query_and_signin).unwrap_err();
        assert!(!err.contains("deploy") && !err.contains("hunter22"), "{err}");
        let pw_query_and_signin = "/srv/build:orchid-7429@forge?PASSWORD=marigold-5102/app";
        let bare_signin_pw_err = scripted(|_| Err("rejected orchid-7429".to_owned()));
        let err = is_free(&bare_signin_pw_err, pw_query_and_signin).unwrap_err();
        assert!(!err.contains("orchid-7429"), "{err}");

        // A sign-in whose password contains `password=...` hides all of it, however long
        // the parent is, with the rest of the secret and any other copy of it.
        let long_parent = format!("/{}", "a".repeat(121));
        for parent in ["/srv", "/srv/west@forge", &long_parent] {
            for rest in ["app", "west@forge", "o:rchid/app"] {
                let path = format!("{parent}/alice:orchid-password=west@forge/{rest}");
                let err = is_free(&timed_out, &path).unwrap_err();
                for secret in ["alice", "orchid", "west", "rchid"] {
                    assert!(!err.contains(secret), "{path:?} -> {err:?}");
                }
            }
            // One that goes on in the next folder, and one in the middle of an address.
            for name in
                ["X-Api-Key: alice@orchid/west", "https://alice:orchid/b:c-password=west@forge"]
            {
                let path = format!("{parent}/{name}/app");
                let err = is_free(&timed_out, &path).unwrap_err();
                for secret in ["alice", "orchid", "west"] {
                    assert!(!err.contains(secret), "{path:?} -> {err:?}");
                }
            }
        }
        assert_eq!(
            is_free(&timed_out, "/srv/alice:orchid-password=west@forge/app").unwrap_err(),
            "The host could not say whether there is something at /srv/…"
        );

        // Mixed-separator UNC share collects the bare password without the following folder,
        // without splitting Unix backslash passwords or evicting later secrets.
        let mixed_unc = r"//server/share/cache\PASSWORD=orchid-7429\checkout";
        let mixed_unc_bare = scripted(|_| Err("rejected orchid-7429".to_owned()));
        let err = is_free(&mixed_unc_bare, mixed_unc).unwrap_err();
        assert!(!err.contains("orchid-7429"), "{err}");

        let unix_bs_word = r"/srv/PASSWORD=permission\west/app";
        let perm_denied = scripted(|_| Err("permission denied".to_owned()));
        assert_eq!(is_free(&perm_denied, unix_bs_word).unwrap_err(), "permission denied");

        let mut many_mixed = String::from("//server/share");
        for i in 0..32 {
            many_mixed.push_str(&format!(r"/cache\PASSWORD=k{i:07}\z"));
        }
        many_mixed.push_str("/PASSWORD=orchid-7429/app");
        let err = is_free(&mixed_unc_bare, &many_mixed).unwrap_err();
        assert!(!err.contains("orchid-7429"), "{err}");

        // Colon-containing assignment keys (`cfg:password=`, `:_authToken=`) stay
        // classified as secret assignments rather than sign-ins.
        let cfg_pw_path = "/srv/cfg:password=orchid@private-west/app";
        let cfg_pw_err = scripted(|_| Err(format!("stat {cfg_pw_path}")));
        let err = is_free(&cfg_pw_err, cfg_pw_path).unwrap_err();
        assert!(!err.contains("orchid") && !err.contains("private-west"), "{err}");

        let npm_tok_err = scripted(|_| Err(":_authToken=orchid@violet-8802".to_owned()));
        let err = is_free(&npm_tok_err, "/srv/:_authToken=orchid@forge/app").unwrap_err();
        assert!(!err.contains("orchid") && !err.contains("violet-8802"), "{err}");

        // Assignment after the host does not suppress sign-in extraction, and an
        // assignment inside a sign-in password still collects the full password.
        let semi_assign_path = "/srv/build:orchid-7429@forge;PASSWORD=marigold-5102/app";
        let err = is_free(&bare_signin_pw_err, semi_assign_path).unwrap_err();
        assert!(!err.contains("orchid-7429"), "{err}");

        let pw_in_signin_path = "/srv/alice:orchid-password=west@forge/app";
        let pw_in_signin_err = scripted(|_| Err("rejected orchid-password=west".to_owned()));
        let err = is_free(&pw_in_signin_err, pw_in_signin_path).unwrap_err();
        assert!(!err.contains("orchid-password") && !err.contains("west"), "{err}");

        // Mixed-separator Git Bash (`/c/...`), `//...`, and `/\server/...` paths
        // collect bare passwords (including in the first backslash piece), while
        // ordinary Unix paths with literal backslashes do not mask unrelated words.
        for path in [
            r"//server/share/PASSWORD=orchid-7429\checkout",
            r"/c/share/cache\PASSWORD=orchid-7429\checkout",
            r"/\server/share/cache\PASSWORD=orchid-7429\checkout",
            r"/cygdrive/c/share/cache\PASSWORD=orchid-7429\checkout",
        ] {
            let err = is_free(&mixed_unc_bare, path).unwrap_err();
            assert!(!err.contains("orchid-7429"), "{path:?} -> {err:?}");
        }
        let unix_nested_bs = r"/srv/cache\PASSWORD=release\candidate/app";
        let release_missing = scripted(|_| Err("release directory missing".to_owned()));
        assert_eq!(
            is_free(&release_missing, unix_nested_bs).unwrap_err(),
            "release directory missing"
        );
        let unix_cygdrive_bs = r"/cygdrive\c/cache\PASSWORD=checkout\candidate/app";
        let checkout_missing = scripted(|_| Err("checkout directory missing".to_owned()));
        assert_eq!(
            is_free(&checkout_missing, unix_cygdrive_bs).unwrap_err(),
            "checkout directory missing"
        );

        // Over 64 PASSWORD= segments on Unix still keep the final password.
        let mut many_unix = String::from("/srv");
        for i in 0..64 {
            many_unix.push_str(&format!("/PASSWORD=k{i:07}"));
        }
        many_unix.push_str(r"/cache\PASSWORD=orchid-7429/app");
        let err = is_free(&mixed_unc_bare, &many_unix).unwrap_err();
        assert!(!err.contains("orchid-7429"), "{err}");

        // Percent-encoded URL delimiters matched by path spans still redact the
        // surrounding remote URL sign-in or query without touching unrelated text.
        let pct_at_err = scripted(|_| {
            Err("failed https://alice:private-dev%40mirror.test/app; missing /tmp/report%3F…txt"
                .to_owned())
        });
        let err = is_free(&pct_at_err, "/srv/dev@forge/app").unwrap_err();
        assert_eq!(err, "failed https://…@mirror.test/app; missing /tmp/report%3F…txt");
        let pct_q_err = scripted(|_| Err("https://forge/app%3Fq=red&v=orchid".to_owned()));
        let err = is_free(&pct_q_err, "/srv/app?q=red").unwrap_err();
        assert_eq!(err, "https://forge/app?…");

        // A path sign-in containing a CLI flag does not break CLI-flag redaction in `error`.
        let flag_signin_path = "/srv/--password dev@forge;PASSWORD=orchid-7429/app";
        let flag_trace_err = scripted(|_| Err("helper --password dev@marigold-5102".to_owned()));
        let err = is_free(&flag_trace_err, flag_signin_path).unwrap_err();
        assert!(!err.contains("dev") && !err.contains("marigold-5102"), "{err}");

        // `RunOutput::reason` redacts JSON-escaped addresses without hiding ordinary Git output.
        for (stderr, expected) in [
            (
                r#"{"url":"https:\/\/alice:s3cret@forge.test/team/App"}"#,
                r#"{"url":"https://…@forge.test/team/App"}"#,
            ),
            (
                r#"{"url":"https:\u002f\u002falice:s3cret@forge.test/team/App"}"#,
                r#"{"url":"https:\u002f\u002f…@forge.test/team/App"}"#,
            ),
            (
                "fatal: not a git repository (or any of the parent directories): .git",
                "fatal: not a git repository (or any of the parent directories): .git",
            ),
            (
                "fatal: unable to access 'https://forge.test/team/App.git/': Could not resolve host: forge.test",
                "fatal: unable to access 'https://forge.test/team/App.git/': Could not resolve host: forge.test",
            ),
            (
                r#"{"url":"https:\/\/forge.test/team/App"}"#,
                r#"{"url":"https:\/\/forge.test/team/App"}"#,
            ),
        ] {
            let out =
                RunOutput { code: Some(128), stderr: format!("{stderr}\n"), ..Default::default() };
            assert_eq!(out.reason(), expected, "{stderr}");
        }
    }

    #[test]
    fn remotes_on_ipv6_servers_are_told_apart_by_their_whole_address() {
        let ours = "ssh://git@[2001:db8::1]/team/app.git";
        for url in [
            "ssh://git@[2001:DB8::1]:2222/team/app",
            "https://[2001:db8::1]:443/team/app.git",
            "git@[2001:db8::1]:team/app.git",
            "[2001:db8::1]:/team/app.git",
            // The same address, written in other ways.
            "ssh://git@[2001:db8:0:0::1]/team/app.git",
            "git@[2001:0db8:0000:0000:0000:0000:0000:0001]:team/app.git",
            "ssh://git@2001:db8::1/team/app.git",
        ] {
            let normalized = normalize_remote_url(url);
            assert_eq!(normalized.as_deref(), Some("[2001:db8::1]/team/app"), "{url}");
            assert!(same_remote(ours, url), "{url}");
            assert_eq!(RemoteId::of(ours), RemoteId::of(url), "{url}");
        }
        for url in [
            "ssh://git@[2001:db8::2]/team/app.git",
            "ssh://git@[2001:db8::2]:22/team/app.git",
            "git@[2001:db8::2]:team/app.git",
            "ssh://git@[2001:db8::1]/team/other.git",
        ] {
            assert!(!same_remote(ours, url), "{url}");
            assert_ne!(RemoteId::of(ours), RemoteId::of(url), "{url}");
        }
        // git takes an address without its brackets too.
        assert!(!same_remote("ssh://2001:db8::1/team/app", "ssh://2001:db8::2/team/app"));
        // A clone's own remote is asked for where the id on record can be an old one.
        let id = RemoteId::of("git@forge.test:team/app.git").expect("a remote");
        assert!(id.may_be_of("https://forge.test/team/app"));
        assert!(!id.may_be_of("https://forge.test/team/other"));
        assert!(id.may_be_of(ours));
        // Brackets in a path are no address.
        let odd = normalize_remote_url("git@forge.test:team/[a]:b.git");
        assert_eq!(odd.as_deref(), Some("forge.test/team/[a]:b"));
    }

    #[test]
    fn a_worktree_list_is_read_without_bare_or_missing_entries() {
        let text = "worktree /srv/app\nHEAD abc\nbranch refs/heads/main\n\n\
                    worktree /srv/wt/fix\nHEAD def\nbranch refs/heads/fix/login\n\n\
                    worktree /srv/wt/loose\nHEAD 123\ndetached\n\n\
                    worktree /srv/wt/gone\nHEAD 456\nbranch refs/heads/gone\nprunable gitdir file points to non-existent location\n\n\
                    worktree /srv/bare.git\nbare\n";
        for end in ['\n', '\0'] {
            assert_eq!(
                parse_worktree_list(&text.replace('\n', &end.to_string()), end),
                vec![
                    ListedHostWorktree { path: "/srv/app".into(), branch: Some("main".into()) },
                    ListedHostWorktree {
                        path: "/srv/wt/fix".into(),
                        branch: Some("fix/login".into())
                    },
                    ListedHostWorktree { path: "/srv/wt/loose".into(), branch: None },
                ]
            );
        }
    }

    #[test]
    fn a_repository_is_cloned_once_and_found_again() {
        let (_dir, runner, remote) = fixture();
        let home = home_dir(&runner).unwrap();
        // The scratch remote is a path, so give it a name both sides agree on.
        let dest = clone_dest(&home, "app");
        assert_eq!(dest, format!("{home}/tempest/repos/app"));
        sh(&runner, &home, &format!("mkdir -p tempest/repos && git clone -q {remote} {dest}"));
        sh(&runner, &dest, "git remote set-url origin git@example.com:team/app.git");

        assert_eq!(ensure_clone(&runner, "https://example.com/team/app", &dest), Ok(Cloned::Found));
        let other = ensure_clone(&runner, "https://example.com/team/other", &dest).unwrap_err();
        assert!(other.contains("not a clone of"), "{other}");

        // Nothing there: the machine clones it.
        let fresh = clone_dest(&home, "fresh");
        assert_eq!(ensure_clone(&runner, &remote, &fresh), Ok(Cloned::New));
        let probe = probe_repo(&runner, &fresh).unwrap().unwrap();
        assert_eq!(probe.main, fresh);
        assert_eq!(probe.origin.as_deref(), Some(remote.as_str()));

        // A file in the way is not replaced, and a failed clone says why.
        sh(&runner, &home, "touch tempest/repos/blocked");
        assert!(ensure_clone(&runner, &remote, &clone_dest(&home, "blocked")).is_err());
        let missing =
            ensure_clone(&runner, &format!("{home}/nowhere.git"), &clone_dest(&home, "x"));
        assert!(missing.unwrap_err().starts_with("Cloning"));
    }

    /// Runs git with a global configuration, which the scratch runner turns off.
    struct WithConfig<R>(R, String);
    impl<R: HostRunner> HostRunner for WithConfig<R> {
        fn run(
            &self,
            argv: &[&str],
            cwd: Option<&str>,
            within: Duration,
        ) -> Result<RunOutput, String> {
            // For its rewrite of a remote's address.
            let mut wrapped = vec!["env", "GIT_CONFIG_COUNT=1", "GIT_CONFIG_KEY_0=include.path"];
            let value = format!("GIT_CONFIG_VALUE_0={}", self.1);
            wrapped.push(&value);
            wrapped.extend_from_slice(argv);
            self.0.run(&wrapped, cwd, within)
        }
    }

    #[test]
    fn a_worktree_that_a_new_clone_would_not_know_is_found_before_cloning() {
        let (_dir, runner, remote) = fixture();
        let home = home_dir(&runner).unwrap();
        let origin = "https://example.test/team/app.git";
        let place = clone_dest(&home, "app");
        let look = |worktrees: &[&str]| clone_place(&runner, origin, worktrees).unwrap();
        // Nothing was ever cloned there.
        assert_eq!(look(&[]), ClonePlace { path: place.clone(), exists: false, orphan: None });

        sh(&runner, &home, &format!("mkdir -p tempest/repos && git clone -q {remote} {place}"));
        sh(&runner, &home, &format!("git clone -q {remote} other"));
        sh(&runner, &place, &format!("git worktree add -q -b one '{home}/its\none'"));
        sh(&runner, &place, &format!("git worktree add -q -b two {home}/two"));
        sh(&runner, &home, "cd other && git worktree add -q -b three ../three");
        let its = format!("{home}/its\none");
        let (two, others) = (format!("{home}/two"), format!("{home}/three"));
        let all = [home.as_str(), "/not/there", &others, &its, &two];
        assert_eq!(look(&all), ClonePlace { path: place.clone(), exists: true, orphan: None });

        sh(&runner, &home, &format!("rm -rf {place}"));
        assert_eq!(
            look(&all),
            ClonePlace { path: place.clone(), exists: false, orphan: Some(its.clone()) }
        );
        assert_eq!(look(&[&others]).orphan, None, "it is another clone's");
        // As git writes it with `worktree.useRelativePaths`.
        std::fs::write(format!("{two}/.git"), "gitdir: ../tempest/repos/app/.git/worktrees/two\n")
            .unwrap();
        assert_eq!(look(&[&others, &two]).orphan, Some(two.clone()));
        // Also when the clone's folder is gone with the ones around it.
        sh(&runner, &home, "rm -rf tempest/repos");
        assert_eq!(look(&all).path, place);
        assert!(look(&all).orphan.is_some());
    }

    /// A machine that is lost once git has cloned there.
    struct LostAfterClone(Scratch);

    impl HostRunner for LostAfterClone {
        fn run(
            &self,
            argv: &[&str],
            cwd: Option<&str>,
            within: Duration,
        ) -> Result<RunOutput, String> {
            if argv.contains(&PHYSICAL_SCRIPT) {
                return Err("it is out of reach".to_owned());
            }
            self.0.run(argv, cwd, within)
        }
    }

    #[test]
    fn a_clone_is_told_of_even_if_the_machine_is_lost_right_after() {
        let (_dir, runner, remote) = fixture();
        let home = home_dir(&runner).unwrap();
        let origin = "https://example.test/team/app.git";
        let config = format!("{home}/gitconfig");
        std::fs::write(&config, format!("[url \"{remote}\"]\n\tinsteadOf = {origin}\n")).unwrap();
        let runner = WithConfig(LostAfterClone(runner), config);
        let dest = clone_dest(&home, "app");
        assert_eq!(ensure_checkout(&runner, Some(origin)), Ok((dest, Cloned::New)));
        assert!(ensure_checkout(&runner, Some(origin)).is_err(), "it was there");
    }

    #[test]
    fn a_sign_in_in_the_address_stays_on_this_machine() {
        for (given, passed_on) in [
            ("https://me:s3cret@example.com/team/app.git", "https://example.com/team/app.git"),
            ("https://s3cret@example.com:8443/team/app", "https://example.com:8443/team/app"),
            ("HTTPS://me:s3@cr#et@example.com/team/app", "HTTPS://example.com/team/app"),
            ("ssh://git:s3cret@example.com:22/team/app", "ssh://git@example.com:22/team/app"),
            ("ssh://:s3cret@example.com/team/app", "ssh://example.com/team/app"),
            // Nothing to take away.
            ("ssh://git@example.com/team/app.git", "ssh://git@example.com/team/app.git"),
            ("git@example.com:team/app.git", "git@example.com:team/app.git"),
            ("https://example.com/@team/app", "https://example.com/@team/app"),
            ("/srv/git/app.git", "/srv/git/app.git"),
        ] {
            assert_eq!(without_sign_in(given), passed_on);
        }

        let (_dir, runner, remote) = fixture();
        let home = home_dir(&runner).unwrap();
        // Only the address without the sign-in leads to the remote here.
        let origin = "https://me:s3cret@example.test/team/app.git";
        let config = format!("{home}/gitconfig");
        let rewrite = |to: &str| {
            let rule = format!("[url \"{to}\"]\n\tinsteadOf = https://example.test/team/app.git\n");
            std::fs::write(&config, rule).unwrap();
        };
        let runner = WithConfig(runner, config.clone());

        rewrite(&format!("{home}/nowhere.git"));
        let error = ensure_checkout(&runner, Some(origin)).unwrap_err();
        assert!(error.starts_with("Cloning https://example.test/team/app.git failed"), "{error}");
        assert!(error.contains("needs access of its own") && !error.contains("s3cret"), "{error}");

        rewrite(&remote);
        let (main, cloned) = ensure_checkout(&runner, Some(origin)).unwrap();
        assert_eq!(cloned, Cloned::New);
        let kept = std::fs::read_to_string(format!("{main}/.git/config")).unwrap();
        assert!(kept.contains("https://example.test/team/app.git"), "{kept}");
        assert!(!kept.contains("s3cret"), "{kept}");
        // It is known for the same repository again.
        assert_eq!(ensure_checkout(&runner, Some(origin)), Ok((main, Cloned::Found)));

        let error = ensure_checkout(&runner, Some("https://s3cret@example.test/")).unwrap_err();
        assert!(!error.contains("s3cret"), "{error}");
    }

    /// Stops the commands with the argument it is given, or cuts off what it says.
    struct Slow<'a>(&'a Scratch, &'static str, bool);
    impl HostRunner for Slow<'_> {
        fn run(
            &self,
            argv: &[&str],
            cwd: Option<&str>,
            within: Duration,
        ) -> Result<RunOutput, String> {
            let mut out = self.0.run(argv, cwd, within)?;
            if argv.contains(&self.1) {
                out = match self.2 {
                    true => RunOutput { truncated: true, ..out },
                    false => RunOutput { code: None, ..Default::default() },
                };
            }
            Ok(out)
        }
    }

    #[test]
    fn a_worktree_made_again_from_another_repository_is_found_there() {
        let (_dir, runner, remote) = fixture();
        let home = runner.home.clone();
        let (a, b, task) = (format!("{home}/a"), format!("{home}/b"), format!("{home}/w/task"));
        sh(
            &runner,
            &home,
            &format!(
                "git clone -q {remote} a && git clone -q {remote} b && mkdir w \
                 && git -C b remote set-url origin git@example.test:team/b.git \
                 && git -C b worktree add -q -b b-side ../w/side"
            ),
        );
        let again = |kept: &[&str]| {
            let kept: Vec<String> = kept.iter().map(|path| path.to_string()).collect();
            list_again(&runner, &a, std::slice::from_ref(&task), &kept).unwrap()
        };
        // The repositories that have it now, by what they are to be kept under.
        let others = |again: &ListedAgain| -> Vec<String> {
            again.others.iter().map(|(there, _)| there.main.clone()).collect()
        };
        let own_lists = |again: &ListedAgain| lists(again.listed.as_ref().unwrap(), &task);
        let is_nowhere = |again: &ListedAgain| {
            again.others.is_empty() && again.plain.is_empty() && again.unsure.is_empty()
        };

        // Nothing is there, or only a folder: also one in another working copy.
        let gone = again(&[&a]);
        assert!(is_nowhere(&gone) && !own_lists(&gone), "{gone:?}");
        sh(&runner, &home, "mkdir w/task");
        assert!(is_nowhere(&again(&[&a])));
        sh(&runner, &home, "git init -q w");
        assert!(is_nowhere(&again(&[&a])));
        // The folder of another one's worktree, copied there, is none of its.
        sh(&runner, &home, "rm -rf w/.git w/task && cp -R w/side w/task");
        assert!(is_nowhere(&again(&[&a, &b])));

        // Made again from the same repository: its own list says so.
        sh(&runner, &home, "rm -rf w/task && git -C a worktree add -q -b task ../w/task");
        let same = again(&[&a]);
        assert!(is_nowhere(&same) && own_lists(&same), "{same:?}");

        // From another one, whether or not that one is kept. The remote is that
        // one's, though this worktree has one of its own.
        sh(
            &runner,
            &home,
            "git -C a worktree remove ../w/task && git -C b worktree add -q -b task ../w/task \
             && git -C b config extensions.worktreeConfig true \
             && git -C b config --unset remote.origin.url \
             && git -C b config --worktree remote.origin.url git@example.test:team/b.git \
             && git -C w/task config --worktree remote.origin.url git@example.test:me/fork.git",
        );
        for kept in [&[a.as_str()][..], &[&a, &b]] {
            let other = again(kept);
            assert_eq!(others(&other), [b.as_str()], "{kept:?}");
            let (there, listing) = &other.others[0];
            assert_eq!(there.origin.as_deref(), Some("git@example.test:team/b.git"));
            assert!(lists(listing, &task) && !own_lists(&other));
            // Of two answers the later one counts, which is to be its own.
            let own = other.listed.as_ref().unwrap();
            assert!(other.asked <= listing.asked && listing.answered <= own.asked);
        }
        // Also when the first one is gone, and so cannot say what it has.
        sh(&runner, &home, "mv a a-gone");
        let without_a = again(&[&a, &b]);
        assert_eq!((others(&without_a), without_a.listed), (vec![b.clone()], None));
        sh(&runner, &home, "mv a-gone a");
        // Git takes its record of one with another end of line, too.
        let record = format!("{b}/.git/worktrees/task/gitdir");
        let recorded = std::fs::read_to_string(&record).unwrap();
        std::fs::write(&record, recorded.replace('\n', "\r\n")).unwrap();
        assert!(lists(&list_worktrees(&runner, &b).unwrap(), &task));
        assert_eq!(others(&again(&[&a])), [b.as_str()], "a record that ends in \\r\\n");
        // One that names it by a way that may not be looked into tells nothing,
        // and one that names a folder which is gone is not its record.
        sh(&runner, &home, "mkdir shut && ln -s ../w shut/w && chmod 000 shut");
        std::fs::write(&record, format!("{home}/shut/w/task/.git\n")).unwrap();
        let shut = again(&[&a]);
        sh(&runner, &home, "chmod 755 shut");
        assert_eq!((shut.unsure.as_slice(), shut.others.len()), (&[task.clone()][..], 0));
        std::fs::write(&record, format!("{home}/w/gone/.git\n")).unwrap();
        assert!(is_nowhere(&again(&[&a])));
        std::fs::write(&record, recorded).unwrap();
        // It has both that are missing: it is one repository.
        let side = format!("{home}/w/side");
        let two = |first: &str, second: &str| {
            let paths = [first.to_owned(), second.to_owned()];
            list_again(&runner, &a, &paths, std::slice::from_ref(&a)).unwrap()
        };
        let both = two(&task, &side);
        assert_eq!(others(&both), [b.as_str()]);
        assert!(lists(&both.others[0].1, &task) && lists(&both.others[0].1, &side));
        // It still lists a locked one whose folder is gone, but at that path
        // there is nothing now, and then one of a third.
        let shown_by_b = |again: &ListedAgain| {
            let of_b = again.others.iter().find(|(there, _)| there.main == b);
            of_b.is_some_and(|(_, listing)| lists(listing, &side))
        };
        sh(&runner, &home, "git -C b worktree lock ../w/side && rm -rf w/side");
        assert!(lists(&list_worktrees(&runner, &b).unwrap(), &side));
        assert!(!shown_by_b(&two(&task, &side)));
        sh(&runner, &home, "cp -R w/task w/side");
        assert!(!shown_by_b(&two(&task, &side)), "a copy of another of its worktrees");
        let line = "git -C b worktree add -q -b line '../w/side\n' && rm -rf w/side \
                    && cp -R 'w/side\n' w/side";
        sh(&runner, &home, line);
        assert!(!shown_by_b(&two(&task, &side)), "a copy of one whose name ends in a line break");
        sh(&runner, &home, "rm -rf w/side && git -C b worktree remove '../w/side\n'");
        sh(
            &runner,
            &home,
            &format!("git clone -q {remote} c && git -C c worktree add -q -b side ../w/side"),
        );
        let c = format!("{home}/c");
        for (first, second) in [(&task, &side), (&side, &task)] {
            let mut each = two(first, second);
            assert!(!shown_by_b(&each));
            each.others.sort_by(|(one, _), (other, _)| one.main.cmp(&other.main));
            assert_eq!(others(&each), [b.as_str(), &c]);
            assert!(lists(&each.others[1].1, &side) && lists(&each.others[0].1, &task));
        }

        // That one was moved, with a link left where it is kept. Of another that
        // is kept, the folder is gone.
        sh(&runner, &home, "mkdir data && mv b data/b && ln -s data/b b");
        let missing = format!("{home}/missing");
        assert_eq!(others(&again(&[&missing, &a, &b])), [b.as_str()]);
        assert_eq!(others(&again(&[&a])), [format!("{home}/data/b")]);

        // Not being told what is there is not the same as it being gone.
        for command in [IS_THERE_SCRIPT, "rev-parse", IS_OWN_SCRIPT, "remote"] {
            let slow = Slow(&runner, command, false);
            let kept = std::slice::from_ref(&a);
            let unsure = list_again(&slow, &a, std::slice::from_ref(&task), kept).unwrap();
            assert_eq!(unsure.unsure, [task.as_str()], "{command}");
            assert!(unsure.others.is_empty() && unsure.plain.is_empty(), "{command}");
        }

        // Its repository is at a path that none can be kept by, as it would be
        // taken for one on a drive.
        struct Renamed<'a>(&'a Scratch, &'a str, &'a str);
        impl HostRunner for Renamed<'_> {
            fn run(
                &self,
                argv: &[&str],
                cwd: Option<&str>,
                within: Duration,
            ) -> Result<RunOutput, String> {
                let Self(runner, real, named) = self;
                let argv: Vec<String> = argv.iter().map(|arg| arg.replace(named, real)).collect();
                let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
                let cwd = cwd.map(|cwd| cwd.replace(named, real));
                let mut out = runner.run(&argv, cwd.as_deref(), within)?;
                out.stdout = out.stdout.replace(real, named);
                Ok(out)
            }
        }
        let real = format!("{home}/data/b");
        for (named, is_plain) in [("/srv/repo", false), ("/C:/repo", true)] {
            let runner = Renamed(&runner, &real, named);
            let kept = std::slice::from_ref(&a);
            let named_so = list_again(&runner, &a, std::slice::from_ref(&task), kept).unwrap();
            assert_eq!(named_so.plain == [task.as_str()], is_plain, "{named}");
            assert_eq!(others(&named_so) == [named], !is_plain, "{named}");
        }

        // The path leads to one through a link: git lists it by another, and the
        // listing says that it leads there.
        sh(
            &runner,
            &home,
            "git -C data/b worktree move w/task ../../w/moved && ln -s moved w/task",
        );
        let linked = again(&[&a, &b]);
        let link_to =
            |to: &str| [LinkedFolder { kept: task.clone(), path: Some(format!("{home}/{to}")) }];
        assert_eq!(others(&linked), [b.as_str()]);
        assert_eq!(linked.others[0].1.linked, link_to("w/moved"));
        assert_eq!(
            (linked.plain.len(), linked.listed.as_ref().unwrap().linked.as_slice()),
            (0, &link_to("w/moved")[..])
        );
        // To a main checkout: there is no second folder for that one.
        sh(&runner, &home, "rm w/task && ln -s ../data/b w/task");
        let to_main = again(&[&a, &b]);
        assert_eq!((to_main.plain.as_slice(), to_main.others.len()), (&[task.clone()][..], 0));
        // Not to a folder inside one, nor to one of the same repository, whose
        // own listing says so.
        sh(&runner, &home, "mkdir w/moved/sub && rm w/task && ln -s moved/sub w/task");
        assert!(is_nowhere(&again(&[&a, &b])));
        sh(
            &runner,
            &home,
            "git -C a worktree add -q -b ours ../w/ours && rm w/task && ln -s ours w/task",
        );
        let ours = again(&[&a, &b]);
        assert!(is_nowhere(&ours));
        assert_eq!(ours.listed.unwrap().linked, link_to("w/ours"));
        // Not being told where it leads is no answer.
        let slow = Slow(&runner, WHERE_SCRIPT, false);
        assert!(list_again(&slow, &a, std::slice::from_ref(&task), &[]).is_err());

        // A clone of its own at that path, and a worktree of a bare one, which
        // is not kept as a repository.
        sh(&runner, &home, &format!("rm -rf w/task && git clone -q {remote} w/task"));
        assert_eq!(others(&again(&[&a, &b])), [task.as_str()]);
        // Git keeps no such record of a main checkout: the file is not git's.
        sh(&runner, &home, "echo old-location > w/task/.git/gitdir");
        assert_eq!(others(&again(&[&a, &b])), [task.as_str()], "a stray gitdir file");
        sh(&runner, &home, "rm -rf w/task && git -C remote.git worktree add -q -b task ../w/task");
        let bare = again(&[&a, &b]);
        assert_eq!((bare.plain.as_slice(), bare.others.len()), (&[task.clone()][..], 0));
        // Not the folder of one of its worktrees, copied there.
        sh(&runner, &home, "mv w/task w/copied && git -C remote.git worktree prune");
        sh(
            &runner,
            &home,
            "rm -rf w/copied && git -C remote.git worktree add -q ../w/bare-side topic \
             && cp -R w/bare-side w/task",
        );
        assert!(is_nowhere(&again(&[&a, &b])));
    }

    /// Looking at the worktree at this path does not end.
    struct Hangs<'a>(&'a Scratch, &'a str);
    impl HostRunner for Hangs<'_> {
        fn run(
            &self,
            argv: &[&str],
            cwd: Option<&str>,
            within: Duration,
        ) -> Result<RunOutput, String> {
            let mut out = self.0.run(argv, cwd, within)?;
            let after = argv.iter().position(|arg| *arg == OF_OTHERS_SCRIPT);
            let at = argv.iter().position(|arg| *arg == self.1);
            // The paths are after the script and its name. Alone, it is told.
            if let (Some(after), Some(at)) = (after, at)
                && argv.len() > after + 3
            {
                let hangs = format!("{} ", at - after - 2);
                let told = out.stdout.lines().filter(|line| !line.starts_with(&hangs));
                out.stdout = told.map(|line| format!("{line}\n")).collect();
                out.code = None;
            }
            Ok(out)
        }
    }

    /// The machine has no processes left for the script that asks whose they are.
    struct Short<'a>(&'a Scratch);
    impl HostRunner for Short<'_> {
        fn run(
            &self,
            argv: &[&str],
            cwd: Option<&str>,
            within: Duration,
        ) -> Result<RunOutput, String> {
            match argv.contains(&OF_OTHERS_SCRIPT) {
                true => Ok(RunOutput { code: Some(2), ..Default::default() }),
                false => self.0.run(argv, cwd, within),
            }
        }
    }

    /// The worktree is deleted when another repository, this one, is listed.
    struct Deletes<'a>(&'a Scratch, &'a str, &'a str);
    impl HostRunner for Deletes<'_> {
        fn run(
            &self,
            argv: &[&str],
            cwd: Option<&str>,
            within: Duration,
        ) -> Result<RunOutput, String> {
            if cwd == Some(self.1) && argv.contains(&"list") {
                let remove = ["git", "worktree", "remove", "--force", self.2];
                self.0.run(&remove, cwd, within)?;
            }
            self.0.run(argv, cwd, within)
        }
    }

    /// The machine is lost when it is to run this script.
    struct Lost<'a>(&'a Scratch, &'static str);
    impl HostRunner for Lost<'_> {
        fn run(
            &self,
            argv: &[&str],
            cwd: Option<&str>,
            within: Duration,
        ) -> Result<RunOutput, String> {
            match argv.contains(&self.1) {
                true => Err("connection lost".to_owned()),
                false => self.0.run(argv, cwd, within),
            }
        }
    }

    /// Git lists a worktree that was deleted by hand when it is locked, and also
    /// when it is not once there is a `.git` at its path again.
    #[test]
    fn a_worktree_another_repository_has_by_now_is_listed_for_that_one_only() {
        let (_dir, runner, remote) = fixture();
        let home = runner.home.clone();
        let (b, c, side) = (format!("{home}/b"), format!("{home}/c"), format!("{home}/w/side"));
        sh(
            &runner,
            &home,
            &format!(
                "git clone -q {remote} b && git clone -q {remote} c && mkdir w \
                 && git -C b worktree add -q -b kept ../w/kept"
            ),
        );
        let kept = format!("{home}/w/kept");
        let branch_in = |runner: &dyn HostRunner, repo: &str| {
            let listed = list_worktrees(runner, repo).unwrap();
            assert!(lists(&listed, repo) && (repo != b || lists(&listed, &kept)), "{listed:?}");
            let found = listed.worktrees.into_iter().find(|worktree| worktree.path == side);
            found.and_then(|worktree| worktree.branch)
        };
        for lock in ["true", "git -C b worktree lock ../w/side"] {
            let is_locked = lock != "true";
            sh(&runner, &home, &format!("git -C b worktree add -q -b old ../w/side && {lock}"));
            assert_eq!(branch_in(&runner, &b).as_deref(), Some("old"));
            // A locked one can be on a disk that is not connected.
            sh(&runner, &home, "rm -rf w/side");
            assert_eq!(branch_in(&runner, &b).is_some(), is_locked);
            sh(&runner, &home, "git -C c worktree add -q -b new ../w/side");
            let (text, _) = printed_worktrees(&runner, &b).unwrap();
            assert!(text.contains(&side), "git itself lists it: {text}");
            assert_eq!(branch_in(&runner, &b), None, "{lock}");
            assert_eq!(branch_in(&runner, &c).as_deref(), Some("new"));
            // Whichever is asked last, it is shown with the one that has it.
            let mut folders = crate::hosts::HostFolders::default();
            for repo in [&b, &c] {
                let kept = serde_json::json!({ "machine": "box", "path": repo, "name": "r" });
                folders.add_repo(serde_json::from_value(kept).unwrap());
            }
            for repo in [&c, &b, &c, &b] {
                let listed = list_worktrees(&runner, repo).unwrap();
                folders.add_listed("box", repo, &listed);
                let shown = folders.find(&format!("ssh://box{side}")).unwrap();
                assert_eq!(shown.repo.as_ref(), Some(&c), "{lock}, after {repo}");
                assert_eq!(shown.branch.as_deref(), Some("new"));
            }
            // It is not this repository's to delete.
            let old_branch = BranchAt {
                name: "old".into(),
                at: branch_target(&runner, &b, "old").unwrap().unwrap(),
            };
            assert!(
                remove_worktree(&runner, &b, &side, HostRemoval::Forced, Some(&old_branch))
                    .is_err()
            );
            // Not being told in time is not the same as it being this one's.
            let all = [kept.as_str(), &side];
            for (script, untold) in [(OF_OTHERS_SCRIPT, &all[..]), (IS_OWN_SCRIPT, &all[1..])] {
                let slow = Slow(&runner, script, false);
                let listed = list_worktrees(&slow, &b).unwrap();
                let mut unsure: Vec<_> = listed.unsure.iter().map(|one| &*one.path).collect();
                unsure.sort_unstable();
                assert_eq!(unsure, untold);
                assert!(lists(&listed, &b) && !lists(&listed, &side));
                assert!(remove_worktree(&slow, &b, &side, HostRemoval::Forced, None).is_err());
                assert_eq!(worktree_at(&slow, &b, &side), Ok(FoundAt::Unsure));
                folders.add_listed("box", &b, &listed);
                let shown = folders.find(&format!("ssh://box{side}")).unwrap();
                assert_eq!(shown.repo.as_ref(), Some(&c));
            }
            // One on a disk that hangs does not hide what is told of the others.
            let listed = list_worktrees(&Hangs(&runner, &kept), &b).unwrap();
            assert!(is_unsure(&listed, &kept) && listed.unsure.len() == 1, "{listed:?}");
            assert!(lists(&listed, &b) && !lists(&listed, &side));
            // Nor is one untold when the script ends early.
            let listed = list_worktrees(&Short(&runner), &b).unwrap();
            assert_eq!(listed.unsure.len(), 2, "{listed:?}");
            let ask = ["/bin/sh", "-c", OF_OTHERS_SCRIPT, "_", &side];
            let no_git = runner.run(&ask, Some(&home), QUICK).unwrap();
            assert_eq!((no_git.code, no_git.stdout.as_str()), (Some(2), ""), "git failed");
            // What is done with one of them asks about it alone.
            for (path, is_ours) in [(&kept, true), (&side, false)] {
                let found = worktree_at(&Hangs(&runner, path), &b, path).unwrap();
                assert_eq!(matches!(found, FoundAt::Worktree(_)), is_ours, "{found:?}");
            }
            // Nor is a lost machine an answer.
            for script in [OF_OTHERS_SCRIPT, IS_OWN_SCRIPT] {
                assert!(list_worktrees(&Lost(&runner, script), &b).is_err());
            }
            // One that is deleted while the host is asked is not there.
            let deletes = Deletes(&runner, &c, &side);
            let kept_repos = [b.clone(), c.clone()];
            let again = list_again(&deletes, &b, std::slice::from_ref(&side), &kept_repos).unwrap();
            assert!(again.plain.is_empty() && again.others.is_empty(), "{again:?}");
            sh(&runner, &home, "git -C c worktree add -q ../w/side new");
            // A clone of its own there is another repository too.
            sh(
                &runner,
                &home,
                &format!("git -C c worktree remove ../w/side && git clone -q {remote} w/side"),
            );
            assert_eq!(branch_in(&runner, &b), None, "{lock}");
            // Also one that git lists by the folder its repository is in. It
            // is there, so what is open in it is not closed.
            sh(
                &runner,
                &home,
                &format!("rm -rf w/side && git clone -q --separate-git-dir=sep {remote} w/side"),
            );
            assert_eq!(branch_in(&runner, &b), None, "{lock}");
            let kept = std::slice::from_ref(&b);
            let again = list_again(&runner, &b, std::slice::from_ref(&side), kept).unwrap();
            assert_eq!((again.plain.as_slice(), again.others.len()), (&[side.clone()][..], 0));
            sh(
                &runner,
                &home,
                "rm -rf sep w/side && git -C c branch -D new && git -C b worktree unlock ../w/side; \
                 git -C b worktree prune && git -C b branch -D old",
            );
        }

        // Its own, by whatever way its `.git` file names the repository.
        sh(
            &runner,
            &home,
            "git -C b worktree add -q -b old ../w/side && ln -s b linked \
             && echo 'gitdir: ../../linked/.git/worktrees/side' > w/side/.git",
        );
        assert_eq!(branch_in(&runner, &b).as_deref(), Some("old"));
        // A folder that is only inside another one's working copy.
        sh(
            &runner,
            &home,
            "git -C b worktree lock ../w/side && rm -rf w/side && mkdir -p w/side/.git \
             && git init -q w",
        );
        assert_eq!(branch_in(&runner, &b).as_deref(), Some("old"));
    }

    #[test]
    fn a_worktree_is_found_by_the_link_left_above_it() {
        let (_dir, runner, remote) = fixture();
        let home = home_dir(&runner).unwrap();
        let line = format!(
            "git clone -q {remote} a && mkdir data work && git -C a worktree add -q -b task \
             ../work/task && mv work data/work && ln -s data/work work \
             && git -C a worktree repair ../data/work/task 2>/dev/null"
        );
        sh(&runner, &home, &line);
        let repo = format!("{home}/a");
        let (task, by_git) = (format!("{home}/work/task"), format!("{home}/data/work/task"));
        let folder = |path: &str, repo: Option<&str>| HostFolder {
            machine: "box".into(),
            path: path.into(),
            name: "x".into(),
            title: None,
            repo: repo.map(str::to_owned),
            branch: None,
        };
        let links = |runner: &dyn HostRunner, folders: &[HostFolder]| {
            let mut listed = list_worktrees(runner, &repo).unwrap();
            assert!(lists(&listed, &by_git) && !lists(&listed, &task));
            note_links(runner, folders, &mut [(&repo, &mut listed)]);
            listed.linked
        };
        let main = folder(&repo, Some(&repo));
        let gone = folder(&format!("{home}/gone\n"), None);
        let task_there = LinkedFolder { kept: task.clone(), path: Some(by_git.clone()) };
        let nowhere = LinkedFolder { kept: gone.path.clone(), path: None };
        let kept = [main.clone(), gone.clone(), folder(&task, Some(&repo))];
        assert_eq!(links(&runner, &kept), [nowhere, task_there.clone()]);
        assert_eq!(links(&runner, &[main.clone(), folder(&task, None)]), [task_there]);
        // Not told is not the same as leading nowhere.
        assert_eq!(links(&Slow(&runner, WHERE_SCRIPT, false), &kept), []);
        // With nothing missing and nothing new, the machine is not asked.
        let same = [main, folder(&by_git, Some(&repo)), gone];
        assert_eq!(links(&runner, &same), []);

        // It is found by the path it is kept by, and deleted by git's alone: the
        // link can lead to another by then.
        let at = |path: &str| match worktree_at(&runner, &repo, path) {
            Ok(FoundAt::Worktree(found)) => Some(found.path),
            Ok(FoundAt::Nothing) => None,
            other => panic!("{path}: {other:?}"),
        };
        assert_eq!(at(&task), Some(by_git.clone()));
        assert_eq!((at(&by_git), at(&home)), (Some(by_git.clone()), None));
        assert!(remove_worktree(&runner, &repo, &task, HostRemoval::Forced, None).is_err());
        let task_branch = BranchAt {
            name: "task".into(),
            at: branch_target(&runner, &repo, "task").unwrap().unwrap(),
        };
        assert_eq!(
            remove_worktree(&runner, &repo, &by_git, HostRemoval::Unforced, Some(&task_branch)),
            Ok(None)
        );
        assert!(!std::path::Path::new(&by_git).exists());
    }

    #[test]
    fn a_folder_git_was_too_slow_about_is_not_called_a_plain_one() {
        let (_dir, runner, remote) = fixture();
        let repo = clone_dest(&home_dir(&runner).unwrap(), "app");
        ensure_clone(&runner, &remote, &repo).unwrap();
        for command in ["rev-parse", "remote", "config"] {
            let error = probe_repo(&Slow(&runner, command, false), &repo).unwrap_err();
            assert_eq!(error, format!("git {command} took too long"));
            assert!(probe_repo(&Slow(&runner, command, true), &repo).is_err(), "{command}");
        }
    }

    #[test]
    fn a_repository_git_cannot_read_is_not_called_a_plain_folder() {
        let (_dir, runner, remote) = fixture();
        let home = home_dir(&runner).unwrap();
        let repo = clone_dest(&home, "app");
        ensure_clone(&runner, &remote, &repo).unwrap();
        let worktree = format!("{home}/task");
        sh(&runner, &repo, &format!("git worktree add -q {worktree}"));
        assert!(probe_repo(&runner, &worktree).unwrap().is_some());

        let config = format!("{repo}/.git/config");
        let good = std::fs::read_to_string(&config).unwrap();
        std::fs::write(&config, format!("{good}[remote")).unwrap();
        let error = probe_repo(&runner, &worktree).unwrap_err();
        assert!(error.contains("bad config"), "{error}");

        // What git says can name an address, whose sign-in is not repeated.
        let named = format!("{home}/https:/build:s3cret@forge.test");
        std::fs::create_dir_all(&named).unwrap();
        std::fs::write(format!("{named}/team"), "[remote").unwrap();
        let include = format!("[include]\n\tpath = {home}/https://build:s3cret@forge.test/team\n");
        std::fs::write(&config, format!("{good}{include}")).unwrap();
        let error = probe_repo(&runner, &worktree).unwrap_err();
        assert!(error.contains("https://…@forge.test/team"), "{error}");
        assert!(!error.contains("s3cret") && !error.contains("build"), "{error}");

        for (said, shown) in [
            (
                "'https://me:s3cret@a.test/x':\n no, git@b.test",
                "'https://…@a.test/x':\n no, git@b.test",
            ),
            ("https://me:s3?cr#et@a.test/x", "https://…@a.test/x"),
            ("https://me:s3/cr://et@a.test/x", "https://…@a.test/x"),
            ("in file /h/https://me:s3 cr\tet@a.test/x", "in file /h/https://…@a.test/x"),
            ("me@here: https://a.test/x", "me@here: https://a.test/x"),
            // An `@` that starts a word (such as a scoped package name) does not
            // eat the error text between an earlier address and it.
            (
                "GET https://registry.example/pkg returned 403 while installing @team/tool",
                "GET https://registry.example/pkg returned 403 while installing @team/tool",
            ),
            (
                "GET https://registry.example/pkg returned 403 while installing '@team/tool'",
                "GET https://registry.example/pkg returned 403 while installing '@team/tool'",
            ),
            (
                "GET https://registry.example/pkg returned 403 while installing @team/tool@1.2.3",
                "GET https://registry.example/pkg returned 403 while installing @team/tool@1.2.3",
            ),
            (
                "GET https://me:s3cret@registry.example/pkg returned 403 while installing @team/tool",
                "GET https://…@registry.example/pkg returned 403 while installing @team/tool",
            ),
            // A password ending in whitespace (or quote) still stays hidden.
            ("https://me:s3cret @a.test/x", "https://…@a.test/x"),
            ("https://me:my pass @a.test/x", "https://…@a.test/x"),
            ("https://:s3cret @a.test/x", "https://…@a.test/x"),
            ("https://me:s3/cr @a.test/x", "https://…@a.test/x"),
            ("https://me:s3cret '@a.test/x'", "https://…@a.test/x'"),
            ("https://me:s3cret'@a.test/x", "https://…@a.test/x"),
            ("https://me:s3cret\"@a.test/x", "https://…@a.test/x"),
            (
                "GET https://me:s3cret @a.test/x returned 403 while installing @team/tool",
                "GET https://…@a.test/x returned 403 while installing @team/tool",
            ),
            ("https://a.test https://me:s3cret @b.test/x", "https://…@b.test/x"),
            ("https://a.test/pkg @foo/https://me:s3cret@b.test/x", "https://…@b.test/x"),
            ("https://a.test\"s3cret @b.test/x", "https://…@b.test/x"),
            ("https:///s3cret @a.test/x", "https://…@a.test/x"),
            // Numeric passwords, host-shaped tokens, and sign-ins directly before
            // a space-then-`@` stay hidden.
            ("fatal: https://deploy:8080 @host/repo", "fatal: https://…@host/repo"),
            ("https://deploy:12/ab @host", "https://…@host"),
            ("https://deploy:99#x @host", "https://…@host"),
            ("https://build:1234 @git.example/repo", "https://…@git.example/repo"),
            ("https://deploy:8080 my pass @host/repo", "https://…@host/repo"),
            ("https://ghp_abcdef1234567890 @github.com/x", "https://…@github.com/x"),
            ("https://glpat-Ab1234567890 @forge.test/repo", "https://…@forge.test/repo"),
            ("https://s3cret @github.com/x", "https://…@github.com/x"),
            ("https://alice.smith:8080 @host/repo", "https://…@host/repo"),
            ("https://localhost:8080 @host/repo", "https://…@host/repo"),
            // Passwords that contain `@` and end in a space stay hidden too.
            ("https://me:p@ss word @a.test/x", "https://…@a.test/x"),
            ("https://build:demo@tail @git.example/repo", "https://…@git.example/repo"),
            ("https://a.test@tail @git.example/repo", "https://…@git.example/repo"),
            (
                "GET https://me:s3@cr@registry.example/pkg returned 403 while installing @team/tool",
                "GET https://…@registry.example/pkg returned 403 while installing @team/tool",
            ),
            // ANSI SGR color sequences around a scoped package or host preserve
            // the error without letting credentials slip past.
            (
                "GET https://registry.example/pkg returned 403 while installing \x1b[36m@team/tool\x1b[0m",
                "GET https://registry.example/pkg returned 403 while installing \x1b[36m@team/tool\x1b[0m",
            ),
            (
                "GET \x1b[34mhttps://registry.example\x1b[0m returned 403 while installing \x1b[1;36m'@team/tool@1.2.3'\x1b[0m",
                "GET \x1b[34mhttps://registry.example\x1b[0m returned 403 while installing \x1b[1;36m'@team/tool@1.2.3'\x1b[0m",
            ),
            ("https://alice.smith:8080 \x1b[36m@host/repo", "https://…@host/repo"),
            ("https://me:s3cret\x1b[36m@a.test/x", "https://…@a.test/x"),
            ("https://registry.example\x1b[0ms3cret @a.test/x", "https://…@a.test/x"),
        ] {
            assert_eq!(without_sign_ins(said), shown, "{said}");
        }

        // An address is read to its last space.
        let spaced =
            "[core]\n\trepositoryformatversion = 0\n[remote \"origin\"]\n\turl = \"/srv/a \"\n";
        std::fs::write(&config, spaced).unwrap();
        let origin = probe_repo(&runner, &worktree).unwrap().unwrap().origin;
        assert_eq!(origin.as_deref(), Some("/srv/a "));

        // Of several, it is the one git fetches from: the first, or the first
        // after an empty one.
        let several = |urls: &[&str]| {
            let urls: String = urls.iter().map(|url| format!("\turl = {url}\n")).collect();
            let text =
                format!("[core]\n\trepositoryformatversion = 0\n[remote \"origin\"]\n{urls}");
            std::fs::write(&config, text).unwrap();
            probe_repo(&runner, &worktree).unwrap().unwrap().origin
        };
        assert_eq!(several(&["/srv/a", "/srv/b"]).as_deref(), Some("/srv/a"));
        assert_eq!(several(&["/srv/a", "\"\"", "/srv/b", "/srv/c"]).as_deref(), Some("/srv/b"));
        assert_eq!(several(&["/srv/a", "\"\""]), None);

        // Nor is an address that is not a line of text taken for one that
        // reads alike.
        let lines = "[remote \"origin\"]\n\turl = \"https://forge.test/app.git\\narchive\"\n";
        std::fs::write(&config, format!("[core]\n\trepositoryformatversion = 0\n{lines}")).unwrap();
        assert_eq!(probe_repo(&runner, &worktree).unwrap().unwrap().origin, None);
        assert!(ensure_clone(&runner, "https://forge.test/app.git", &repo).is_err());
        let path = b"[remote \"origin\"]\n\turl = /srv/app-\xfe.git\n";
        let core = "[core]\n\trepositoryformatversion = 0\n";
        std::fs::write(&config, [core.as_bytes(), path].concat()).unwrap();
        assert_eq!(probe_repo(&runner, &worktree).unwrap().unwrap().origin, None);
        std::fs::write(&config, good).unwrap();

        // A bare one has no working copy, and a worktree without its
        // repository is only a folder.
        assert_eq!(probe_repo(&runner, &remote), Ok(None));
        std::fs::remove_dir_all(&repo).unwrap();
        assert_eq!(probe_repo(&runner, &worktree), Ok(None));
    }

    #[test]
    fn a_repository_at_the_top_of_a_windows_drive_is_one() {
        /// What git and the shell say where `D:/` is a checkout, and the home.
        struct AtRoot;
        impl HostRunner for AtRoot {
            fn run(
                &self,
                argv: &[&str],
                _: Option<&str>,
                _: Duration,
            ) -> Result<RunOutput, String> {
                let (code, stdout) = match argv {
                    [.., "--show-toplevel"] => (0, "D:/\n"),
                    [.., "--git-common-dir"] => (0, "D:/.git\n"),
                    ["/bin/sh", ..] => (0, "D:/"),
                    [.., "remote"] => (0, ""),
                    _ => (1, ""),
                };
                Ok(RunOutput { code: Some(code), stdout: stdout.into(), ..Default::default() })
            }
        }
        let probe = probe_repo(&AtRoot, "D:/").unwrap().expect("a repository");
        assert_eq!((probe.toplevel.as_str(), probe.main.as_str()), ("D:/", "D:/"));
        assert_eq!(home_dir(&AtRoot).unwrap(), "D:/");
        assert_eq!(worktree_dest("D:/", "D:/", "fix"), "D:/tempest/worktrees/D/fix");
        let home = "C:/Users/me";
        assert_eq!(
            worktree_dest(home, "C:/app", "fix"),
            format!("{home}/tempest/worktrees/C-app/fix")
        );
        // Elsewhere a colon is part of a name like any other.
        assert_eq!(worktree_dest("/h", "/srv/a:b", "fix"), "/h/tempest/worktrees/srv-a:b/fix");
        // The sign-in of a clone that is called as its address is goes no further.
        for (repo, slug) in [
            ("/srv/https:/me:s3cret@git.example/app", "git.example-app"),
            ("/srv/https://me:s3cret@git.example/app", "git.example-app"),
            ("/srv/s3cret@localhost/app", "localhost-app"),
            ("/srv/s3cret@git.example:8443/app", "git.example:8443-app"),
            ("/srv/s3cret@10.0.0.5/app", "10.0.0.5-app"),
            ("/srv/https:/s3cret@127.1/app", "127.1-app"),
            ("/srv/https:/s3cret@v2/app", "v2-app"),
            ("/srv/https:/git.example/app?access_token=s3cret", "git.example-app"),
            ("/srv/https:/git.example/app?access_token=a@s3cret", "git.example-app"),
            ("/srv/https:/git.example/app/?access_token=s3cret", "git.example-app"),
            ("/srv/releases:/app@v2/web", "app@v2-web"),
            ("/project@..", "project@.."),
            ("/srv/me:s3@cret@git.example/app", "git.example-app"),
            ("/srv/s3cret@git.example/app", "git.example-app"),
            ("/srv/app@2/web", "app@2-web"),
            ("/srv/app@2.0/web", "app@2.0-web"),
            ("/srv/git@git.example/app", "git@git.example-app"),
        ] {
            let dest = format!("/h/tempest/worktrees/{slug}/fix");
            assert_eq!(worktree_dest("/h", repo, "fix"), dest);
        }
        // Git names the clone by another path when that one goes through a link.
        let said = "dubious ownership in '/srv/me:s3cret@git.example/app'";
        let shown = without_sign_ins_of_path("/srv/me:s3cret@git.example/current", said);
        assert_eq!(shown, "dubious ownership in '/srv/git.example/app'");
        let nested = "/srv/x@mirror/me:s3cret@x@git.example/app";
        assert_eq!(without_sign_ins_of_path(nested, nested), "/srv/mirror/git.example/app");
        assert!(worktree_dest(home, "C:/app@2", "fix").ends_with("/C-app@2/fix"));
        // What its path tells to be a password is one wherever git names it.
        let said = "fatal: cannot access '/mnt/orchid-4827/app'";
        let shown = without_sign_ins_of_path("/srv/PASSWORD=orchid-4827/app", said);
        assert_eq!(shown, "fatal: cannot access '/mnt/…'");
        // Also where it is not written as it is in the path.
        for said in ["at /mnt/orchid-\u{1b}[1m4827\u{1b}[0m", r#"{"at": "/mnt/orchid\u002d4827"}"#]
        {
            let shown = without_sign_ins_of_path("/srv/PASSWORD=orchid-4827/app", said);
            assert!(!shown.contains("4827"), "{shown}");
        }
    }

    #[test]
    fn a_plain_folder_is_told_from_a_failure_whatever_git_calls_it() {
        /// A git that fails with these words, cut off or not.
        struct Says(&'static str, bool);
        impl HostRunner for Says {
            fn run(&self, _: &[&str], _: Option<&str>, _: Duration) -> Result<RunOutput, String> {
                let (code, stderr, truncated) = (Some(128), self.0.into(), self.1);
                Ok(RunOutput { code, stderr, truncated, ..Default::default() })
            }
        }
        for plain in [
            "fatal: not a git repository (or any of the parent directories): .git",
            // A worktree whose repository is gone, in git 2.54 and in 2.56.
            "fatal: not a git repository: (null)",
            "fatal: gitfile does not point to a valid repository: /w/task/.git",
            "fatal: this operation must be run in a work tree",
        ] {
            assert_eq!(probe_repo(&Says(plain, false), "/w/task"), Ok(None), "{plain}");
        }
        for failure in [
            "fatal: bad config line 1 in file /r/.git/config",
            "fatal: detected dubious ownership in repository at '/r'",
            "fatal: bad config line 1 in file /srv/not a git repository/app/.git/config",
            "fatal: bad config line 1 in file /fatal: not a git repository/.git/config",
        ] {
            assert_eq!(probe_repo(&Says(failure, false), "/w/task"), Err(failure.to_owned()));
        }
        // Cut off, it can have lost the `@` that tells where a sign-in ends.
        for cut in [
            "fatal: bad config line 1 in file /h/https://build:s3cret",
            "s3cret@forge.test/team",
            "fatal: not a git repository",
        ] {
            let said = "what it said was cut off".to_owned();
            assert_eq!(probe_repo(&Says(cut, true), "/w/task"), Err(said.clone()), "{cut}");
            assert_eq!(list_worktrees(&Says(cut, true), "/w/task"), Err(said), "{cut}");
        }
        let error = list_worktrees(&Says("fatal: https://build:s3cret@a.test/x", false), "/w/task");
        assert_eq!(error, Err("fatal: https://…@a.test/x".to_owned()));
    }

    #[test]
    fn a_token_in_the_path_of_an_address_is_noticed_and_not_shown() {
        let token = "a1b2c3d4e5f6a7b8c9d0";
        for (url, shown) in [
            (
                format!("https://forge.test/{token}/team/app.git"),
                "https://forge.test/…/team/app.git",
            ),
            (
                format!("https://me:pw@forge.test/t/glpat-{token}/app/"),
                "https://forge.test/t/…/app/",
            ),
        ] {
            assert!(may_hold_token(&url), "{url}");
            assert_eq!(shown_address(&url), shown);
        }
        for url in [
            "https://forge.test/team/app.git",
            "https://forge.test/acme-2024-platform-team/kubernetes/app.git",
            "https://dev.azure.test/acme/My%20Project%20Name/_git/app",
            // A repository can be called anything.
            "https://gist.test/a1b2c3d4e5f6a7b8c9d0.git",
            "https://forge.test/a1b2c3d4e5f6a7b8c9d0/",
            // Over ssh it is a key that gives access.
            "ssh://git@forge.test/a1b2c3d4e5f6a7b8c9d0/app.git",
            "git@forge.test:a1b2c3d4e5f6a7b8c9d0/app.git",
            "/srv/a1b2c3d4e5f6a7b8c9d0/app.git",
        ] {
            assert!(!may_hold_token(url), "{url}");
            assert_eq!(shown_address(url), url);
        }
        // One that asks for something is never cloned, only named in an error.
        let asks = "https://forge.test/app.git?token=s3cret";
        assert_eq!(clone_name(asks), None);
        for asks in ["token=s3cret/route", "token=s3cret&next=/app.git", "ref=refs/heads/main"] {
            assert_eq!(clone_name(&format!("https://forge.test/team/app.git?{asks}")), None);
            assert_eq!(clone_name(&format!("https://forge.test:443?{asks}")), None);
        }
        assert_eq!(clone_name("https://me:p?w@forge.test/app.git").as_deref(), Some("app"));
        assert_eq!(clone_name("ssh://git@forge.test/what?/app.git").as_deref(), Some("app"));
        // A line that names a token in another way is left out.
        let value = "token=a1b2c3d4e5f6a7b8";
        for (part, said, shown) in [
            (value, "no /token=a1b2c3d4e5f6a7b8/app\nfatal: 403", "no /…/app\nfatal: 403"),
            (value, "bad token 'a1b2c3d4e5f6a7b8'\nfatal: 403", "…\nfatal: 403"),
            ("glpat-a1b2c3d4e5f6a7b8", "no a1b2c3d4%65%35f6a7b8", "…"),
            ("token=a1b2c3d4=private", "no a1b2c3d4=private", "…"),
            ("token=foo=a1b2c3d4/a1b2c3d4-private", "no foo=a1b2c3d4-private", "…"),
            ("token=foo=a1b2c3d4/a1b2c3d4-private", "no /token=foo=a1b2c3d4-private/", "…"),
            ("token=a1b2c3d4%2Fprivate", "no a1b2c3d4/private", "…"),
            ("token=a1b2c3d4%2Fprivate", "no /token=a1b2c3d4/private/app", "…"),
            ("tenant1234567890/tenant1234567890%2Fkey", "no /tenant1234567890/key/app", "…"),
            ("tenant1234567890/tenant1234567890%2Fkey", "no /tenant1234567890/key", "…"),
            ("a1b2c3d4e5f6%0Asecret%2Fx", "no /a1b2c3d4e5f6\nsecret/x/app\nfatal: 403", "…"),
            ("a1b2c3d4e5f6%0Asecret%2Fx", "fatal: 403\n", "fatal: 403\n"),
            ("token=my%20a1b2c3d4", "no 'my a1b2c3d4'", "…"),
        ] {
            let url = format!("https://forge.test/{part}/app.git");
            assert_eq!(without_tokens_of(&url, said), shown);
        }
        // So is one that names what is given in the query.
        for (asks, said, shown) in [
            ("token=s3cret", "bad token 's3cret'\nfatal: 403", "…\nfatal: 403"),
            ("a=1&token=s%33cret;b", "bad token%3Ds3cre%74", "…"),
            ("s3cret", "remote: s3cret\n", "…\n"),
            ("token=s3cret", "no s3crets here", "…"),
            ("token=s3cret", "fatal: 403", "fatal: 403"),
            ("token=%2Bs3+cret=", "no x+s3+cret=y", "…"),
            ("token=its-s3cret", "no xits-s3cretx", "…"),
            ("token=ab+c%2Bd", "token 'ab c+d' expired\nfatal: 403", "…\nfatal: 403"),
            ("token=+abcdefg", "no  abcdefgXYZ", "…"),
            ("token=+1+", "helper returned exit(1)", "helper returned exit(1)"),
            ("token=swordfish+", "remote: rejected token 'swordfish'\nfatal: 403", "…\nfatal: 403"),
            ("token=+swordfish", "remote: rejected token 'swordfish'\nfatal: 403", "…\nfatal: 403"),
            (
                "token=+swordfish+",
                "remote: rejected token 'swordfish'\nfatal: 403",
                "…\nfatal: 403",
            ),
            ("token=a1b2c3d4+", "remote: rejected token 'a1b2c3d4'", "…"),
            (
                "token=1234567+",
                "remote: rejected token '1234567'",
                "remote: rejected token '1234567'",
            ),
            ("token=swordfish%20", "remote: rejected token 'swordfish'", "…"),
            ("token=%20swordfish+", "remote: rejected token 'swordfish'", "…"),
            ("token=s%77ordfish+", "remote: rejected token 'swordfish'", "…"),
            (
                "token=s%33cret+",
                "remote: rejected token 's3cret'",
                "remote: rejected token 's3cret'",
            ),
            ("token=%2520%2520%2520+", "remote:   three spaces", "remote:   three spaces"),
            ("token=%2520%2520%2520+", "remote: rejected '%20%20%20'", "…"),
            ("token=swordfish%FF+", "remote: rejected token 'swordfish%FF'", "…"),
            ("token=swordfish%FF+", "remote: rejected token 'swordfish%ff'", "…"),
            ("token=+swordfish%FF%20", "remote: rejected token 'swordfish%FF'", "…"),
            ("token=swordfish%FF%20", "remote: rejected token 'swordfish%FF'", "…"),
            ("token=%20blue%20bird%FF%20", "remote: rejected 'blue+bird%FF'", "…"),
            ("token=+blue+bird+", "remote: rejected 'blue+bird'\nfatal: 403", "…\nfatal: 403"),
            ("token=blue+river+", "remote: rejected 'blue+river'\nfatal: 403", "…\nfatal: 403"),
            ("token=blue%20river+", "remote: rejected 'blue+river'\nfatal: 403", "…\nfatal: 403"),
            ("token=+abc?defg+", "remote: rejected 'abc?defg'\nfatal: 403", "…\nfatal: 403"),
            ("token=+abc;defg+", "remote: rejected 'abc;defg'\nfatal: 403", "…\nfatal: 403"),
            ("token=blue%22river+", r#"remote: {"rejected":"blue\"river"}"#, "…"),
            ("token=blue%22river+", r#"remote: {"rejected":"blue\u0022river"}"#, "…"),
            ("token=blue%5Criver+", r#"remote: {"rejected":"blue\\river"}"#, "…"),
            ("token=blue%2Friver+", r#"remote: {"rejected":"blue\/river"}"#, "…"),
            ("token=blue%3Criver+", r#"remote: {"rejected":"blue\u003criver"}"#, "…"),
            ("token=bluecaf%C3%A9", r#"remote: {"rejected":"bluecaf\u00e9"}"#, "…"),
            (
                "token=blue%F0%9F%98%80river+",
                r#"remote: {"rejected":"blue\ud83d\ude00river"}"#,
                "…",
            ),
            ("token=blue%0Ariver+", r#"remote: {"rejected":"blue\nriver"}"#, "…"),
            ("token=blue%0Ariver+", "remote: blue\nremote: river\nfatal: 403", "…\n…\nfatal: 403"),
            (
                "token=blue%0Ariver+",
                "remote: blue        \nremote: river\nfatal: 403",
                "…\n…\nfatal: 403",
            ),
            (
                "token=blue%0Ariver+",
                "remote: blue\x1b[K\nremote: river\nfatal: 403",
                "…\n…\nfatal: 403",
            ),
            (
                "token=blue%0Ariver+",
                "remote: blue\r\nremote: river\r\nfatal: 403",
                "…\n…\nfatal: 403",
            ),
            (
                "token=blue%0A%0Ariver+",
                "remote: blue\nremote:\nremote: river\nfatal: 403",
                "…\nremote:\n…\nfatal: 403",
            ),
            ("token=blue%0Driver+", "remote: blue\rremote: river", "…"),
            ("token=a", r#"remote: {"reason":"\u0061\u0020failed"}"#, "…"),
            ("token=+", "no token here", "no token here"),
            ("token=%20+", "no-token", "no-token"),
            ("token=%0b%0b", "no %0B%0B\nfatal: 403", "…\nfatal: 403"),
            ("token=", "no token", "no token"),
        ] {
            let url = format!("https://forge.test/app.git?{asks}");
            assert_eq!(without_tokens_of(&url, said), shown, "{asks}");
        }
        // However long it is, what does not name it is shown.
        let long = format!("https://forge.test/token{}a1b2c3d4/app.git", "=".repeat(8192));
        assert_eq!(without_tokens_of(&long, "repository unavailable"), "repository unavailable");
        assert_eq!(trim_encoded_whitespace("%+9swordfish%FF"), "%+9swordfish%FF");
        assert_eq!(trim_encoded_whitespace(" %20swordfish%FF%C2%A0"), "swordfish%FF");
        assert_eq!(shown_address(asks), "https://forge.test/app.git?…");
        // Where the path ends, a token in it does too.
        for (end, shown) in [("?ref=x/app.git", "?…"), ("#mirror/app.git", "#…")] {
            let url = format!("https://forge.test/a1b2c3d4e5f6a7b8{end}");
            assert_eq!(shown_address(&url), format!("https://forge.test/…{shown}"));
        }
        // Nothing hidden brings out what is beside it.
        for (url, shown) in [
            ("/project123456789%3F/project123456789?token=s3cret", "/…/project123456789?…"),
            ("/%3Fabcdefgh12345678/app.git?abcdefgh12345678&token=s3cret", "/…/app.git?…"),
            ("/%74enant1234567890/tenant1234567890-s3cr3t9876543210/app.git", "/…/…/app.git"),
            ("/a1b2c3d4e5f6a7b8c9d0?token=s3cret/app.git", "/…?…"),
        ] {
            let url = format!("https://forge.test{url}");
            assert_eq!(shown_address(&url), format!("https://forge.test{shown}"));
            let said = without_tokens_of(&url, &format!("no '{}'", percent_decode(&url)));
            assert!(!said.contains("s3cr3t"), "{said}");
        }
    }

    #[test]
    fn a_failed_clone_or_fetch_shows_no_sign_in_or_token() {
        /// A machine whose own settings lead git elsewhere, with a sign-in.
        struct Refused(Scratch);
        impl HostRunner for Refused {
            fn run(
                &self,
                argv: &[&str],
                cwd: Option<&str>,
                within: Duration,
            ) -> Result<RunOutput, String> {
                let to = match argv {
                    ["git", "clone", _, url, _] => url.replace("forge.test", "me:pw@mirror.test"),
                    ["git", "fetch", ..] => "https://s3cret@mirror.test".to_owned(),
                    _ => return self.0.run(argv, cwd, within),
                };
                // A server can name the path with other escapes, or none.
                let stderr = format!(
                    "remote: no /a1b2c3d4e5f6a7b8c9d0/ or /a%31b2c3%644e5f6a7b8c9d0/\nfatal: unable to access '{to}/': error: 403\n"
                );
                Ok(RunOutput { code: Some(128), stderr, ..Default::default() })
            }
        }
        let (_dir, runner, remote) = fixture();
        let repo = clone_dest(&home_dir(&runner).unwrap(), "here");
        ensure_clone(&runner, &remote, &repo).unwrap();
        let runner = Refused(runner);

        let origin = "https://forge.test/%61%31b2c3d4e5f6a7b8c9d0/team/app.git";
        assert_eq!(
            ensure_checkout(&runner, Some(origin)),
            Err("Cloning https://forge.test/…/team/app.git failed:\nremote: no /…/ or /…/\n\
                 fatal: unable to access 'https://…@mirror.test/…/team/app.git/': error: 403"
                .to_owned())
        );
        let new = NewHostWorktree {
            repo: &repo,
            name: "fix",
            branch: None,
            use_existing_branch: false,
            start_from: None,
        };
        let warnings = create_worktree(&runner, &new).unwrap().warnings.join("\n");
        assert!(warnings.contains("'https://…@mirror.test/': error: 403"), "{warnings}");
        assert!(!warnings.contains("s3cret"), "{warnings}");
    }

    #[test]
    fn an_address_in_what_a_machine_said_shows_no_token_or_query() {
        let token = "a1b2c3d4e5f6a7b8c9d0";
        for (said, shown) in [
            (
                "no access to https://forge.test/a1b2c3d4e5f6a7b8c9d0/app.git?access_token=s3cret",
                "no access to https://forge.test/…/app.git?…",
            ),
            (
                "fatal: unable to access 'https://me:pw@forge.test/a%31b2c3d4e5f6a7b8c9d0/team/app.git/': 403",
                "fatal: unable to access 'https://…@forge.test/…/team/app.git/': 403",
            ),
            // Where an address ends is a guess: its last part is hidden too.
            (
                "fatal: 'https://forge.test/a1b2c3d4e5f6a7b8c9d0/' not found",
                "fatal: 'https://forge.test/…/' not found",
            ),
            (
                "in https://forge.test/team/app.git#a1b2c3d4e5f6a7b8c9d0.",
                "in https://forge.test/team/app.git#…",
            ),
            (
                "https://forge.test/team/app.git\nhttp://x.test/v1/a1b2c3d4e5f6a7b8c9d0",
                "https://forge.test/team/app.git\nhttp://x.test/v1/…",
            ),
            // An `@` in the query, the fragment or the path ends no sign-in.
            (
                "no https://forge.test/app?account=user@private.example, sorry",
                "no https://…@… sorry",
            ),
            (
                "fatal: 'https://me:pw@forge.test/app#user@private.example/x' not found",
                "fatal: 'https://…@…' not found",
            ),
            (
                "https://forge.test/app?next=https://b.test@private.example\nno, me@b.test",
                "https://…@…\nno, me@b.test",
            ),
            (
                "no https://forge.test/me@a1b2c3d4e5f6a7b8c9d0/app.git?token=s3cret",
                "no https://…@…/app.git?…",
            ),
            ("no https://forge.test/a1b2c3d4@e5f6a7b8", "no https://…@…"),
            ("no https://forge.test/@team/app", "no https://…@team/app"),
            ("see https://forge.test/app?a=1 or me@b.test", "see https://…@b.test"),
            ("ssh://git@forge.test/what?/me@v1/app", "ssh://…@v1/app"),
            // An apostrophe in an address does not end it.
            (
                "no https://forge.test/o'brien/app?access_token=s3cret here",
                "no https://forge.test/o'brien/app?… here",
            ),
            (
                "fatal: 'https://forge.test/o'brien/a1b2c3d4e5f6a7b8c9d0/app.git/': 403",
                "fatal: 'https://forge.test/o'brien/…/app.git/': 403",
            ),
            ("no 'https://forge.test/app?token=it's3cret'.", "no 'https://forge.test/app?…'."),
            (
                "fatal: 'https://forge.test/app?as=me@o'brien.example' not found",
                "fatal: 'https://…@…' not found",
            ),
            (
                "'file:///srv/app','https://forge.test/app?token=s3cret'",
                "'file:///srv/app','https://forge.test/app?…'",
            ),
            // An address inside an `ssh://` or `file://` path is still redacted.
            (
                "ssh:///srv/https://example.test/app?token=t0k3n",
                "ssh:///srv/https://example.test/app?…",
            ),
            (
                "ssh:///srv/https://alice:s3cret@example.test/app?token=t0k3n",
                "ssh://…@example.test/app?…",
            ),
            (
                "ssh:///srv/https://example.test/a1b2c3d4@e5f6a7b8/app?token=t0k3n",
                "ssh://…@…/app?…",
            ),
            (
                "ssh:///srv/https://example.test/a1b2c3d4@e5f6a7b8/b1c2d3e4f5a6b7c8d9e0/app",
                "ssh://…@…/…/app",
            ),
            ("ssh://box/srv/https://example.test/ssh:/a1b2c3d4@e5f6a7b8/app", "ssh://…@…/app"),
            (
                "ssh://box/srv/https://example.test/ssh:/me@other.test/app?token=t0k3n",
                "ssh://…@other.test/app?…",
            ),
            (
                "file:///srv/https://example.test/app?token=t0k3n",
                "file:///srv/https://example.test/app?…",
            ),
            // Single-slash addresses for known schemes (as POSIX path normalisation leaves).
            ("/srv/https:/alice:s3cret@example.test/app", "/srv/https:/…@example.test/app"),
            ("/srv/https:/example.test/app?token=t0k3n", "/srv/https:/example.test/app?…"),
            ("/srv/https:/example.test/a1b2c3d4e5f6a7b8c9d0/app", "/srv/https:/example.test/…/app"),
            (
                "/srv/HTTPS:/alice:s3cret@example.test/app?token=t0k3n",
                "/srv/HTTPS:/…@example.test/app?…",
            ),
            ("/srv/https:/example.test/app?user=a@s3cret", "/srv/https:/…@…"),
            ("/srv/https:/example.test/a1b2c3d4@e5f6a7b8/app", "/srv/https:/…@…/app"),
            (
                "ssh:///srv/https:/alice:s3cret@example.test/app?token=t0k3n",
                "ssh://…@example.test/app?…",
            ),
            (
                "ssh:///srv/https:/example.test/app?token=t0k3n",
                "ssh:///srv/https:/example.test/app?…",
            ),
            (
                "/srv/ssh:/alice:s3cret@example.test/a1b2c3d4e5f6a7b8c9d0/app",
                "/srv/ssh:/…@example.test/a1b2c3d4e5f6a7b8c9d0/app",
            ),
            // Drive letters, PATH entries, SCP hosts and arbitrary names before `:/` stay intact.
            (
                "C:/Users/me/a1b2c3d4e5f6a7b8c9d0/app?keep=1",
                "C:/Users/me/a1b2c3d4e5f6a7b8c9d0/app?keep=1",
            ),
            (
                "PATH=/usr/bin:/opt/a1b2c3d4e5f6a7b8c9d0/bin",
                "PATH=/usr/bin:/opt/a1b2c3d4e5f6a7b8c9d0/bin",
            ),
            (
                "git@forge.test:/a1b2c3d4e5f6a7b8c9d0/app",
                "git@forge.test:/a1b2c3d4e5f6a7b8c9d0/app",
            ),
            ("/srv/releases:/app@v2/web", "/srv/releases:/app@v2/web"),
            ("file:/srv/a1b2c3d4e5f6a7b8c9d0/app.git", "file:/srv/a1b2c3d4e5f6a7b8c9d0/app.git"),
            // A name, and a path over ssh or on the machine, are left as they are.
            (
                "fatal: repository 'https://forge.test/team/tempest-rs.git/' not found",
                "fatal: repository 'https://forge.test/team/tempest-rs.git/' not found",
            ),
            (
                "ssh://…@forge.test/a1b2c3d4e5f6a7b8c9d0/app.git",
                "ssh://…@forge.test/a1b2c3d4e5f6a7b8c9d0/app.git",
            ),
            (
                "file:///srv/a1b2c3d4e5f6a7b8c9d0/app.git",
                "file:///srv/a1b2c3d4e5f6a7b8c9d0/app.git",
            ),
            (
                "fatal: not a git repository: /w/a1b2c3d4e5f6a7b8c9d0",
                "fatal: not a git repository: /w/a1b2c3d4e5f6a7b8c9d0",
            ),
            (
                "fatal: 'file:///srv/c#tools/app.git' is not one",
                "fatal: 'file:///srv/c#tools/app.git' is not one",
            ),
            // A later word starting with `@` (like a scoped package) keeps the error
            // text while still redacting sign-ins, queries and tokens before it.
            (
                "GET https://registry.example/pkg returned 403 while installing @team/tool",
                "GET https://registry.example/pkg returned 403 while installing @team/tool",
            ),
            (
                "GET https://registry.example/pkg returned 403 while installing \"@team/tool\"",
                "GET https://registry.example/pkg returned 403 while installing \"@team/tool\"",
            ),
            (
                "GET https://registry.example/pkg returned 403 (@team/tool) and [@org/other]",
                "GET https://registry.example/pkg returned 403 (@team/tool) and [@org/other]",
            ),
            (
                "GET https://registry.example/pkg returned 403 while installing `@team/tool@1.2.3`",
                "GET https://registry.example/pkg returned 403 while installing `@team/tool@1.2.3`",
            ),
            (
                "GET https://registry.example:8443/pkg returned 403 while installing @team/tool",
                "GET https://registry.example:8443/pkg returned 403 while installing @team/tool",
            ),
            (
                "GET https://[::1]:8443/pkg returned 403 while installing @team/tool",
                "GET https://[::1]:8443/pkg returned 403 while installing @team/tool",
            ),
            (
                "GET http://localhost:3000/pkg returned 403 while installing @team/tool",
                "GET http://localhost:3000/pkg returned 403 while installing @team/tool",
            ),
            (
                "GET https://server01.example.com/pkg returned 403 while installing @team/tool",
                "GET https://server01.example.com/pkg returned 403 while installing @team/tool",
            ),
            (
                "GET https://d123456789abcd.cloudfront.net/pkg returned 403 while installing @team/tool",
                "GET https://d123456789abcd.cloudfront.net/pkg returned 403 while installing @team/tool",
            ),
            (
                "GET https://registry.example/pkg returned 403 while installing \x1b[36m@team/tool\x1b[0m",
                "GET https://registry.example/pkg returned 403 while installing \x1b[36m@team/tool\x1b[0m",
            ),
            (
                "GET (https://registry.example:443.) returned 403 while installing @team/tool",
                "GET (https://registry.example:443.) returned 403 while installing @team/tool",
            ),
            (
                "file:///srv/repo returned 403 while installing @team/tool",
                "file:///srv/repo returned 403 while installing @team/tool",
            ),
            (
                "/srv/https:/registry.example/pkg returned 403 while installing @team/tool",
                "/srv/https:/registry.example/pkg returned 403 while installing @team/tool",
            ),
            (
                "GET https://me:s3cret@registry.example/pkg?token=t0k3n returned 403 while installing @team/tool",
                "GET https://…@registry.example/pkg?… returned 403 while installing @team/tool",
            ),
            (
                "GET https://registry.example/pkg?token=t0k3n returned 403 while installing @team/tool",
                "GET https://registry.example/pkg?… returned 403 while installing @team/tool",
            ),
            (
                "GET https://registry.example/pkg?account=user@private.example returned 403 while installing @team/tool",
                "GET https://…@… returned 403 while installing @team/tool",
            ),
            (
                "GET https://registry.example/a1b2c3d4@e5f6a7b8/pkg returned 403 while installing @team/tool",
                "GET https://…@…/pkg returned 403 while installing @team/tool",
            ),
            (
                "ssh://a.test or https://git@b.test/pkg?token=t0k3n while installing @team/tool",
                "ssh://…@b.test/pkg?… while installing @team/tool",
            ),
            (
                "ssh://a.test or https://b.test/pkg?key=a@s3cret while installing @team/tool",
                "ssh://…@… while installing @team/tool",
            ),
            (
                "ssh://box https://me:pw@a.test/https://b.test/a1b2c3d4e5f6a7b8/pkg failed for @team/tool",
                "ssh://…@a.test/https://b.test/…/pkg failed for @team/tool",
            ),
            (
                "GET https://me:s3cret @a.test/pkg?token=t0k3n returned 403 while installing @team/tool",
                "GET https://…@a.test/pkg?… returned 403 while installing @team/tool",
            ),
            ("fatal: https://deploy:8080 @host/repo", "fatal: https://…@host/repo"),
            ("https://ghp_abcdef1234567890 @github.com/x", "https://…@github.com/x"),
            ("https://glpat-Ab1234567890 @forge.test/repo", "https://…@forge.test/repo"),
            ("https://build:1234 @git.example/repo", "https://…@git.example/repo"),
            ("https://me:p@ss word @a.test/x", "https://…@a.test/x"),
            ("https://build:demo@tail @git.example/repo", "https://…@git.example/repo"),
        ] {
            assert_eq!(without_secrets(said), shown, "{said}");
            assert_eq!(without_secrets(shown), shown, "idempotent: {shown}");
        }
        let out = RunOutput {
            code: Some(128),
            stderr: format!("fatal: no https://forge.test/{token}/app.git?token=s3cret\n"),
            ..Default::default()
        };
        assert_eq!(out.reason(), "fatal: no https://forge.test/…/app.git?…");

        // What kept git from being run at all names it too.
        struct Unreachable;
        impl HostRunner for Unreachable {
            fn run(&self, _: &[&str], _: Option<&str>, _: Duration) -> Result<RunOutput, String> {
                Err("no access to https://forge.test/a1b2c3d4e5f6a7b8c9d0/app.git?access_token=s3cret".to_owned())
            }
        }
        assert_eq!(
            probe_repo(&Unreachable, "/w/task"),
            Err("no access to https://forge.test/…/app.git?…".to_owned())
        );
    }

    #[test]
    fn a_failed_fetch_or_redirected_clone_shows_no_token_of_the_address_there() {
        /// A machine whose own settings send git to a mirror with a token in
        /// its path, which the server names in other ways too.
        struct Mirrored(Scratch);
        const MIRROR: &str = "https://mirror.test/a1b2c3d4e5f6a7b8c9d0/team/app.git";
        impl HostRunner for Mirrored {
            fn run(
                &self,
                argv: &[&str],
                cwd: Option<&str>,
                within: Duration,
            ) -> Result<RunOutput, String> {
                let stderr = match argv {
                    ["git", "ls-remote", "--get-url", "https://forge.test/team/app.git"] => {
                        let stdout = format!("{MIRROR}\n");
                        return Ok(RunOutput { code: Some(0), stdout, ..Default::default() });
                    }
                    ["git", "clone", ..] | ["git", "fetch", ..] => {
                        "remote: token 'a1b2c3d4e5f6a7b8c9d0' was revoked\nfatal: 403\n"
                    }
                    _ => return self.0.run(argv, cwd, within),
                };
                Ok(RunOutput { code: Some(128), stderr: stderr.to_owned(), ..Default::default() })
            }
        }
        let (_dir, runner, remote) = fixture();
        let repo = clone_dest(&home_dir(&runner).unwrap(), "here");
        ensure_clone(&runner, &remote, &repo).unwrap();
        // The clone's own address, as git there tells it.
        sh(&runner, &repo, &format!("git remote set-url origin {MIRROR}"));
        let runner = Mirrored(runner);

        assert_eq!(
            ensure_checkout(&runner, Some("https://forge.test/team/app.git")),
            Err("Cloning https://forge.test/team/app.git failed:\n…\nfatal: 403".to_owned())
        );
        let new = NewHostWorktree {
            repo: &repo,
            name: "fix",
            branch: None,
            use_existing_branch: false,
            start_from: None,
        };
        let warnings = create_worktree(&runner, &new).unwrap().warnings.join("\n");
        assert!(warnings.ends_with(":\n…\nfatal: 403"), "{warnings}");
        assert!(!warnings.contains("a1b2c3d4e5f6a7b8c9d0"), "{warnings}");

        // A token can be the last part of the address there, too.
        let last = "https://mirror.test/team/a1b2c3d4e5f6a7b8c9d0";
        sh(&runner.0, &repo, &format!("git remote set-url origin {last}"));
        let new = NewHostWorktree {
            repo: &repo,
            name: "fix2",
            branch: None,
            use_existing_branch: false,
            start_from: None,
        };
        let warnings = create_worktree(&runner, &new).unwrap().warnings.join("\n");
        assert!(!warnings.contains("a1b2c3d4e5f6a7b8c9d0"), "{warnings}");
    }

    #[test]
    fn a_failed_fetch_shows_no_sign_in_or_token_that_the_server_names_alone() {
        /// A machine that says this address is where git went, and this of why
        /// it failed.
        struct Went(Option<&'static str>);
        impl HostRunner for Went {
            fn run(&self, _: &[&str], _: Option<&str>, _: Duration) -> Result<RunOutput, String> {
                let url = self.0.ok_or("the connection was lost")?;
                Ok(RunOutput { code: Some(0), stdout: format!("{url}\n"), ..Default::default() })
            }
        }
        let shown = |went: Option<&'static str>, code: Option<i32>, said: &str| {
            let out = RunOutput { code, stderr: said.to_owned(), ..Default::default() };
            failed_with(&Went(went), "/r", Source::Remote("origin"), &out)
        };
        for (url, said, expected) in [
            // The password, however short or common, and what may be one.
            ("https://me:pw@forge.test/app.git", "remote: pw is wrong\n403", "…\n403"),
            ("https://me:p%40w@forge.test/app.git", "remote: 'p@w' is wrong\n403", "…\n403"),
            ("https://me:p?w@forge.test/app.git", "remote: p?w is wrong\n403", "…\n403"),
            ("https://me:pw@forge.test?to=me@b.test", "remote: pw is wrong\n403", "…\n403"),
            ("https://me:p?w@forge.test?to=a@b.test", "remote: p?w is wrong\n403", "…\n403"),
            ("https://me:p#w@forge.test?to=a@b.test#c", "remote: p#w is wrong\n403", "…\n403"),
            ("https://s3cret:x@forge.test/app.git", "remote: no s3cret\n403", "…\n403"),
            ("https://s3cret@forge.test/app.git", "remote: no s3cret\n403", "…\n403"),
            ("ssh://git:pw@forge.test/app.git", "git: pw is wrong", "…"),
            // One with a space at its end, where the message has its own.
            ("https://a.test/x?t=private+", "fatal: 403\nno private \n", "fatal: 403\n…"),
            ("https://a.test/x?t=+private", "\n private expired\n403\n", "…\n403"),
            ("https://a.test/x?t=+1+", "helper returned exit(1)", "helper returned exit(1)"),
            // A server can trim a leading or trailing space before repeating a token.
            (
                "https://forge.example/app.git?token=swordfish+",
                "remote: rejected token 'swordfish'\nfatal: 403",
                "…\nfatal: 403",
            ),
            (
                "https://forge.example/app.git?token=a1b2c3d4e5f6a7b8+",
                "remote: rejected token 'a1b2c3d4e5f6a7b8'\nfatal: 403",
                "…\nfatal: 403",
            ),
            (
                "https://forge.example/app.git?token=+swordfish+",
                "remote: rejected token 'swordfish'\nfatal: 403",
                "…\nfatal: 403",
            ),
            (
                "https://forge.example/app.git?token=swordfish%20",
                "remote: rejected token 'swordfish'\nfatal: 403",
                "…\nfatal: 403",
            ),
            (
                "https://me:swordfish%20@forge.example/app.git",
                "remote: rejected 'swordfish'\nfatal: 403",
                "…\nfatal: 403",
            ),
            (
                "https://me:p?x=1@forge.example/app.git?token=+abc?defg+",
                "remote: rejected 'abc?defg'\nfatal: 403",
                "…\nfatal: 403",
            ),
            (
                "https://forge.example/app.git?token=blue%22river+",
                r#"remote: {"rejected":"blue\"river"}"#,
                "…",
            ),
            (
                "https://forge.example/app.git?token=blue%0Ariver+",
                "remote: blue\nremote: river\nfatal: 403",
                "…\n…\nfatal: 403",
            ),
            (
                "https://me:enant1234567890%2Fswordfish@forge.test/tenant1234567890/app.git",
                r#"remote: rejected /\u0074enant1234567890/swordfish"#,
                "…",
            ),
            ("https://a.test/x?t=%0a", "fatal: 403\n", "fatal: 403"),
            // A `+` is one in a password.
            ("https://me:not+found@forge.test/app", "remote: not found", "remote: not found"),
            ("https://me:not+found@forge.test/app", "remote: no not+found", "…"),
            // A plain user name is shown; a short password inside another word is still hidden.
            (
                "https://git:pw@forge.test/app.git",
                "fatal: no 'https://git:pw@forge.test/app.git'\nnot a git user\nnot a git pwd",
                "fatal: no 'https://…@forge.test/app.git'\nnot a git user\n…",
            ),
            // A short value of the query, with an `@` in it or not.
            ("https://forge.test/app.git?key=abc", "remote: key abc expired\n403", "…\n403"),
            ("https://forge.test?key=me@b.test", "remote: no me@b.test\n403", "…\n403"),
        ] {
            assert_eq!(shown(Some(url), Some(128), said), expected, "{url}");
        }
        // Where it went is not known, or not asked: a guess at what is a token.
        let said = "remote: token 'a1b2c3d4e5f6a7b8c9d0' was revoked\n\
                    fatal: unable to access 'https://gitlab123.forge.test/team/app.git/': 403";
        let expected = "remote: token '…' was revoked\n\
                        fatal: unable to access 'https://gitlab123.forge.test/team/app.git/': 403";
        assert_eq!(shown(None, Some(128), said), expected);
        assert_eq!(shown(Some("https://forge.test/app.git"), None, said), expected);
        // Nor is it when the remote was removed since: git can then take its
        // name for an address, and settings can have another for that.
        let (_dir, runner, _) = fixture();
        let out = RunOutput { code: Some(128), stderr: said.to_owned(), ..Default::default() };
        let seed = format!("{}/seed", runner.home);
        let origin = Source::Remote("origin");
        assert_eq!(failed_with(&runner, &seed, origin, &out), expected);
        sh(&runner, &seed, "git config url.https://other.test/.insteadOf origin");
        assert_eq!(failed_with(&runner, &seed, origin, &out), expected);
        sh(&runner, &seed, "git remote add origin https://forge.test/app.git");
        sh(&runner, &seed, "git config url.https://went.test/.insteadOf https://forge.test/");
        let went = address_there(&runner, &seed, origin);
        assert_eq!(went.as_deref(), Some("https://went.test/app.git"));
        let went = address_there(&runner, &seed, Source::Address("https://forge.test/app.git"));
        assert_eq!(went.as_deref(), Some("https://went.test/app.git"));
        // An address can look like a name.
        for address in ["git@forge.test:app.git", "/srv/app.git", "../mirror.git", "mirror"] {
            let went = address_there(&runner, &seed, Source::Address(address));
            assert_eq!(went.as_deref(), Some(address));
        }
        // An address that was given is known, if not where that led.
        let given = Source::Address("https://forge.test/app.git?t=private+");
        let out = RunOutput { code: Some(1), stderr: "no private \n".into(), ..Default::default() };
        assert_eq!(failed_with(&Went(None), "/r", given, &out), "…");
        assert_eq!(failed_with(&Went(None), "/r", origin, &out), "no private");
        let said = "fatal: token=glpat-a1b2c3d4e5f6/x, (a1b2c3d4e5f6a7b8c9d0)";
        assert_eq!(shown(None, Some(128), said), "fatal: token=…, (…)");
        let said = "fatal: id=a1b2c3d4e5f6a7b8/x, (a1b2c3d4e5f6a7b8c9d0)";
        assert_eq!(shown(None, Some(128), said), "fatal: …, (…)");
        let said = "fatal: a1b2c3d4e5f6a7b8=https://forge.test/app";
        assert_eq!(shown(None, Some(128), said), "fatal: …://forge.test/app");

        // A JSON-escaped address in Git stderr hides its sign-in, query and tokens too.
        assert_eq!(
            shown(
                Some("https://forge.example/repo"),
                Some(128),
                r#"remote: {"upstream":"https:\/\/me:orchard@mirror.example\/repo"}"#,
            ),
            r#"remote: {"upstream":"https://…@mirror.example/repo"}"#
        );
        // A JSON-escaped URL-shaped password echoed by the server still hides its line.
        assert_eq!(
            shown(
                Some("https://me:https%3A%2F%2Fprivatephrase%3Fx@forge.example/repo"),
                Some(128),
                r#"remote: {"err":"https:\/\/privatephrase?x"}"#,
            ),
            "…"
        );
        // Changing hex case on a non-UTF-8 percent escape in a password still hides its line.
        for echoed in [
            "remote: rejected orchard%ff\nfatal: 403",
            "remote: rejected orchard%Ff\nfatal: 403",
            "remote: rejected orch%61rd%ff\nfatal: 403",
            "remote: rejected orchard\u{FFFD}\nfatal: 403",
        ] {
            assert_eq!(
                shown(Some("https://me:orchard%FF@forge.example/repo"), Some(128), echoed),
                "…\nfatal: 403",
                "{echoed}"
            );
        }
        assert_eq!(
            shown(
                Some("https://me:orchard%FF%0Awinter%FE@forge.example/repo"),
                Some(128),
                "remote: orchard%ff\nremote: winter%fe\nfatal: 403",
            ),
            "…\n…\nfatal: 403"
        );
        // Literal `%+X` is not a hex escape and still matches literally.
        assert_eq!(
            shown(
                Some("https://me:secret%+fword@forge.example/repo"),
                Some(128),
                "remote: bad password secret%+fword\nfatal: 403",
            ),
            "…\nfatal: 403"
        );
        assert_eq!(
            shown(
                Some("https://me:orchard%+1@forge.example/repo"),
                Some(128),
                "remote: rejected orchard%+1\nfatal: 403",
            ),
            "…\nfatal: 403"
        );
        // Unicode and ASCII whitespace trimmed from a password with a non-UTF-8 byte still match.
        assert_eq!(
            shown(
                Some("https://me:swordfish%FF%C2%A0@forge.example/repo"),
                Some(128),
                "remote: rejected swordfish%ff\nfatal: 403",
            ),
            "…\nfatal: 403"
        );
        assert_eq!(
            shown(
                Some("https://me:orchid%FF%C2%A0%20@forge.example/repo"),
                Some(128),
                "remote: rejected orchid%ff%C2%A0\nfatal: 403",
            ),
            "…\nfatal: 403"
        );
        assert_eq!(
            shown(
                Some("https://me:%20orchard%C2%A0%20@forge.example/repo"),
                Some(128),
                "remote: rejected [orchard\u{00A0}]\nfatal: 403",
            ),
            "…\nfatal: 403"
        );
        // A password with literal backslashes (`\/`) echoed verbatim is still hidden even when `\/` unescaping ran.
        assert_eq!(
            shown(
                Some("https://me:https%3A%5C%2F%5C%2Fprivatephrase%3Fx@forge.example/repo"),
                Some(128),
                r"remote: rejected https:\/\/privatephrase?x",
            ),
            "…"
        );
    }

    #[test]
    fn a_failed_fetch_without_origin_hides_rewritten_password_and_tokens() {
        // When `git remote get-url` fails (no remote named `origin`), git may
        // have rewritten `origin` via `url.*.insteadOf`, or `origin` may have
        // been removed since: hide secrets from the rewritten address AND
        // token-like words.
        let (_dir, runner, _) = fixture();
        let seed = format!("{}/seed", runner.home);
        sh(
            &runner,
            &seed,
            "git config url.https://me:passphrase@forge.example/repo.insteadOf origin",
        );
        let out = RunOutput {
            code: Some(128),
            stderr: "remote: passphrase is wrong\n\
                     remote: token 'a1b2c3d4e5f6a7b8c9d0' was revoked\n\
                     fatal: unable to access 'https://gitlab123.forge.test/team/app.git/': 403\n"
                .to_owned(),
            ..Default::default()
        };
        assert_eq!(
            failed_with(&runner, &seed, Source::Remote("origin"), &out),
            "…\n\
             remote: token '…' was revoked\n\
             fatal: unable to access 'https://gitlab123.forge.test/team/app.git/': 403"
        );

        // Secrets from the rewritten address are hidden before token-like
        // words, so a secret containing a token-like piece plus a plain tail
        // cannot leak the tail.
        sh(
            &runner,
            &seed,
            "git config --unset url.https://me:passphrase@forge.example/repo.insteadOf && \
             git config url.https://me:a1b2c3d4e5f6a7b8,pw@forge.example/repo.insteadOf origin",
        );
        let out = RunOutput {
            code: Some(128),
            stderr: "remote: rejected a1b2c3d4e5f6a7b8,pw\nfatal: 403\n".to_owned(),
            ..Default::default()
        };
        assert_eq!(failed_with(&runner, &seed, Source::Remote("origin"), &out), "…\nfatal: 403");

        // When `git remote get-url` times out or cannot be run, do not issue a
        // second lookup to `git ls-remote --get-url`.
        struct NoFallback(Result<RunOutput, String>);
        impl HostRunner for NoFallback {
            fn run(
                &self,
                argv: &[&str],
                _: Option<&str>,
                _: Duration,
            ) -> Result<RunOutput, String> {
                assert_ne!(argv.get(1), Some(&"ls-remote"), "unexpected fallback: {argv:?}");
                self.0.clone()
            }
        }
        let timed_out = RunOutput { code: None, ..Default::default() };
        let err_out = RunOutput {
            code: Some(128),
            stderr: "remote: token 'a1b2c3d4e5f6a7b8c9d0' was revoked\n".to_owned(),
            ..Default::default()
        };
        for response in [Err("disconnected".to_owned()), Ok(timed_out)] {
            assert_eq!(
                failed_with(&NoFallback(response), "/r", Source::Remote("origin"), &err_out),
                "remote: token '…' was revoked"
            );
        }

        // End-to-end: `create_worktree` in a clone whose only remote is
        // `upstream`, with `insteadOf` rewriting `origin` to a URL with a
        // password that the server repeats in its error.
        struct RewrittenOriginFetch(Scratch);
        impl HostRunner for RewrittenOriginFetch {
            fn run(
                &self,
                argv: &[&str],
                cwd: Option<&str>,
                within: Duration,
            ) -> Result<RunOutput, String> {
                if matches!(argv, ["git", "fetch", "--prune", "origin"]) {
                    return Ok(RunOutput {
                        code: Some(128),
                        stderr: "remote: passphrase is wrong\nfatal: 403\n".to_owned(),
                        ..Default::default()
                    });
                }
                self.0.run(argv, cwd, within)
            }
        }
        let (_dir, runner, remote) = fixture();
        let repo = clone_dest(&home_dir(&runner).unwrap(), "upstream-only");
        ensure_clone(&runner, &remote, &repo).unwrap();
        sh(&runner, &repo, "git remote rename origin upstream");
        sh(
            &runner,
            &repo,
            "git config url.https://me:passphrase@forge.example/repo.insteadOf origin",
        );
        let new = NewHostWorktree {
            repo: &repo,
            name: "fix",
            branch: None,
            use_existing_branch: false,
            start_from: None,
        };
        let warnings =
            create_worktree(&RewrittenOriginFetch(runner), &new).unwrap().warnings.join("\n");
        assert!(warnings.ends_with(":\n…\nfatal: 403"), "{warnings}");
        assert!(!warnings.contains("passphrase"), "{warnings}");
    }

    #[test]
    fn a_failed_fetch_hides_url_shaped_short_multiline_lossy_and_unverified_passwords() {
        /// A host where `git remote get-url` reports no remote and
        /// `git ls-remote --get-url` returns a scripted response.
        struct FallbackSays(Result<RunOutput, String>);
        impl HostRunner for FallbackSays {
            fn run(
                &self,
                argv: &[&str],
                _: Option<&str>,
                _: Duration,
            ) -> Result<RunOutput, String> {
                match argv {
                    ["git", "remote", "get-url", _] => Ok(RunOutput {
                        code: Some(2),
                        stderr: "error: No such remote 'origin'\n".to_owned(),
                        ..Default::default()
                    }),
                    ["git", "ls-remote", "--get-url", _] => self.0.clone(),
                    _ => unreachable!("unexpected argv: {argv:?}"),
                }
            }
        }
        let rewritten = |url: &str, lossy: bool, said: &str| {
            let runner = FallbackSays(Ok(RunOutput {
                code: Some(0),
                stdout: format!("{url}\n"),
                stdout_lossy: lossy,
                ..Default::default()
            }));
            let out = RunOutput { code: Some(128), stderr: said.to_owned(), ..Default::default() };
            failed_with(&runner, "/r", Source::Remote("origin"), &out)
        };

        // F1: URL-shaped password echoed by the server (partially redacted by
        // `without_secrets`) still hides its line, while a sign-in inside the
        // remote's own URL that `without_secrets` replaced whole stays shown.
        assert_eq!(
            rewritten(
                "https://me:https%3A%2F%2Fprivatephrase%3Fx@forge.example/repo",
                false,
                "remote: rejected https://privatephrase?x\nfatal: 403\n",
            ),
            "…\nfatal: 403"
        );
        assert_eq!(
            rewritten(
                "https://me:https%3A%2F%2Fprivatephrase%3Fx@forge.example/repo",
                false,
                "fatal: no 'https://me:https%3A%2F%2Fprivatephrase%3Fx@forge.example/repo'\n",
            ),
            "fatal: no 'https://…@forge.example/repo'"
        );
        assert_eq!(
            rewritten(
                "https://me:privatephrase%3Fx@forge.example/repo",
                false,
                "remote: rejected https://privatephrase?x\nfatal: 403\n",
            ),
            "…\nfatal: 403"
        );
        assert_eq!(
            rewritten(
                "https://me:https%3A%2F%2Fu%3Ap%40privatephrase%2Frepo@forge.example/repo",
                false,
                "fatal: http://forge.example/repo rejected https://u:p@privatephrase/repo\n",
            ),
            "…"
        );

        // F2: A raw non-UTF-8 byte in the repository path still hides an intact
        // password; a lossy byte inside the authority or query fails closed.
        assert_eq!(
            rewritten(
                "https://me:passphrase@forge.example/proj-\u{FFFD}/repo",
                true,
                "remote: passphrase is wrong\nfatal: 403\n",
            ),
            "…\nfatal: 403"
        );
        assert_eq!(
            rewritten(
                "https://me:pw\u{FFFD}secret@forge.example/repo",
                true,
                "remote: pw%ffsecret is wrong\nfatal: 403\n",
            ),
            UNCHECKED_HOST_ADDRESS
        );
        assert_eq!(
            rewritten(
                "https://forge.example/repo?k=pw\u{FFFD}secret",
                true,
                "remote: pw%ffsecret is wrong\nfatal: 403\n",
            ),
            UNCHECKED_HOST_ADDRESS
        );

        // F3: A short password fused into an identifier is still hidden.
        assert_eq!(
            rewritten(
                "https://me:peach@forge.example/repo",
                false,
                "remote: invalid account svcpeach\nfatal: 403\n",
            ),
            "…\nfatal: 403"
        );

        // F4: A multiline password split across Git's per-line `remote: `
        // prefix is still hidden per line while unrelated diagnostics stay.
        assert_eq!(
            rewritten(
                "https://me:summer%0Awinter@forge.example/repo",
                false,
                "remote: summer\nremote: winter\n",
            ),
            "…\n…"
        );
        assert_eq!(
            rewritten(
                "https://me:summer%0D%0Awinter@forge.example/repo",
                false,
                "remote: summer\nremote: winter\n",
            ),
            "…\n…"
        );
        assert_eq!(
            rewritten(
                "https://me:summer%0Awinter@forge.example/repo",
                false,
                "remote: summer\nfatal: certificate verification failed\n",
            ),
            "…\nfatal: certificate verification failed"
        );
        assert_eq!(
            rewritten(
                "https://me:maple%0Awinter@forge.example/repo",
                false,
                "remote: maple\nfatal: repository moved to forge.example/new-repo\n",
            ),
            "…\nfatal: repository moved to forge.example/new-repo"
        );
        assert_eq!(
            rewritten(
                "https://me:summer%0Awinter@forge.example/repo",
                false,
                "fatal: no 'https://me:summer%0Awinter@forge.example/repo'\nfatal: 403\n",
            ),
            "fatal: no 'https://…@forge.example/repo'\nfatal: 403"
        );

        // F5: When the fallback `ls-remote --get-url` fails, times out, is
        // truncated, or cannot run, fail closed so an ordinary password cannot
        // leak.
        let fetch_err = RunOutput {
            code: Some(128),
            stderr: "remote: passphrase is wrong\nfatal: 403\n".to_owned(),
            ..Default::default()
        };
        for fallback in [
            Err("disconnected".to_owned()),
            Ok(RunOutput { code: None, ..Default::default() }),
            Ok(RunOutput {
                code: Some(128),
                stderr: "fatal: bad config\n".to_owned(),
                ..Default::default()
            }),
            Ok(RunOutput {
                code: Some(0),
                stdout: "https://me:pass".to_owned(),
                truncated: true,
                ..Default::default()
            }),
        ] {
            let shown =
                failed_with(&FallbackSays(fallback), "/r", Source::Remote("origin"), &fetch_err);
            assert_eq!(shown, UNCHECKED_HOST_ADDRESS);
            assert!(!shown.contains("passphrase"), "{shown}");
        }
    }

    #[test]
    fn a_main_checkout_is_found_by_the_link_it_is_kept_by() {
        let (_dir, runner, _) = fixture();
        let home = home_dir(&runner).unwrap();
        // A name can have a quote or a line break in it, and end in one.
        sh(
            &runner,
            &home,
            "mkdir -p srv \"it's\" data 'data\n' && ln -s ../data srv/app \
             && ln -s 'nowhere' srv/gone && ln -s '../data\n' srv/break",
        );
        let at = |path: &str| format!("{home}/{path}");
        let kept = [at("srv/gone"), at("it's"), at("srv/break"), at("srv/app"), at("removed")];
        let find = |main: &str| kept_main(&runner, &kept, &at(main));
        assert_eq!(find("data"), Ok(at("srv/app")));
        assert_eq!(find("data\n"), Ok(at("srv/break")));
        assert_eq!(find("it's"), Ok(at("it's")));
        assert_eq!(find("srv"), Ok(at("srv")), "none leads there");
        assert_eq!(kept_main(&runner, &[], "/data"), Ok("/data".to_owned()));

        // Not told is not the same as none.
        struct Says(Result<RunOutput, String>);
        impl HostRunner for Says {
            fn run(&self, _: &[&str], _: Option<&str>, _: Duration) -> Result<RunOutput, String> {
                self.0.clone()
            }
        }
        let code = |code| Ok(RunOutput { code, ..Default::default() });
        let printed = Ok(RunOutput { code: Some(0), stdout: "/x\n".into(), ..Default::default() });
        for said in [code(None), code(Some(127)), Err("no https://me:pw@a.test".into()), printed] {
            let error = kept_main(&Says(said), &kept, "/data").unwrap_err();
            assert!(!error.contains("pw"), "{error}");
        }
    }

    #[test]
    fn asking_for_a_commit_shows_no_token_of_an_address() {
        /// Cannot run the fetch, and says so with the address in it.
        struct Unable(Scratch, &'static str);
        impl HostRunner for Unable {
            fn run(
                &self,
                argv: &[&str],
                cwd: Option<&str>,
                within: Duration,
            ) -> Result<RunOutput, String> {
                match argv.contains(&self.1) {
                    true => Err("no https://me:pw@forge.test/app.git?token=s3cret".to_owned()),
                    false => self.0.run(argv, cwd, within),
                }
            }
        }
        let (_dir, runner, remote) = fixture();
        let repo = clone_dest(&home_dir(&runner).unwrap(), "app");
        ensure_clone(&runner, &remote, &repo).unwrap();
        let mut unable = Unable(runner, "");
        for argument in ["cat-file", "remote", "fetch"] {
            unable.1 = argument;
            let error = ensure_commit(&unable, &repo, &"a".repeat(40)).unwrap_err();
            assert_eq!(error, "no https://…@forge.test/app.git?…", "{argument}");
        }
    }

    #[test]
    fn a_host_s_sign_in_goes_no_further_than_the_probe() {
        let (_dir, runner, remote) = fixture();
        let repo = clone_dest(&home_dir(&runner).unwrap(), "app");
        ensure_clone(&runner, &remote, &repo).unwrap();
        sh(
            &runner,
            &repo,
            "git remote set-url origin https://build:s3cret@forge.test/team/app.git",
        );
        let probe = probe_repo(&runner, &repo).unwrap().unwrap();
        assert_eq!(probe.origin.as_deref(), Some("https://forge.test/team/app.git"));

        /// Does not get to run the commands with the argument it is given.
        struct Unable(Scratch, &'static str);
        impl HostRunner for Unable {
            fn run(
                &self,
                argv: &[&str],
                cwd: Option<&str>,
                within: Duration,
            ) -> Result<RunOutput, String> {
                match argv.contains(&self.1) {
                    true => Err("no access to https://build:s3cret@forge.test/app".to_owned()),
                    false => self.0.run(argv, cwd, within),
                }
            }
        }
        let mut unable = Unable(runner, "");
        for argument in ["rev-parse", "remote", "--get-all"] {
            unable.1 = argument;
            let error = probe_repo(&unable, &repo).unwrap_err();
            assert_eq!(error, "no access to https://…@forge.test/app", "{argument}");
        }
    }

    #[test]
    fn a_remote_s_id_is_the_same_for_the_same_repository() {
        let of = |url: &str| RemoteId::of(url).expect("a remote");
        let app = of("git@forge.test:team/app.git");
        for url in [
            "https://build:s3cret@forge.test/team/app",
            "ssh://git@FORGE.test:2222/team/app.git/",
            "https://forge.test/team/app",
        ] {
            assert!(same_remote(url, "git@forge.test:team/app.git"));
            assert_eq!(of(url), app, "{url}");
        }
        for url in
            ["https://forge.test/team/app?token=s3cret", "https://forge.test/s3cret/team/app"]
        {
            assert_ne!(of(url), app);
            assert!(!of(url).0.contains("s3cret"));
        }
        assert_eq!(RemoteId::of("/srv/git/app.git"), None);
    }

    #[test]
    fn a_repository_is_told_from_another_by_a_commit() {
        let (_dir, runner, remote) = fixture();
        let home = home_dir(&runner).unwrap();
        let repo = clone_dest(&home, "app");
        ensure_clone(&runner, &remote, &repo).unwrap();
        let commit = head_commit(&runner, &repo).unwrap();
        assert_eq!(has_commit(&runner, &repo, &commit), Ok(true));
        let another = format!("{home}/another");
        sh(&runner, &home, &format!("git init -q {another}"));
        assert_eq!(has_commit(&runner, &another, &commit), Ok(false));
        assert!(head_commit(&runner, &another).is_err(), "it has none yet");
        std::fs::write(format!("{another}/.git/config"), "[remote").unwrap();
        assert!(has_commit(&runner, &another, &commit).unwrap_err().contains("bad config"));
        assert_eq!(has_commit(&runner, &repo, "--all"), Ok(false));
        // A branch can be called what a commit's name could start with.
        sh(&runner, &repo, "git branch deadbee");
        assert_eq!(has_commit(&runner, &repo, "deadbee"), Ok(false));

        /// A git that says more than the commit it is asked for.
        struct Prints(String);
        impl HostRunner for Prints {
            fn run(&self, _: &[&str], _: Option<&str>, _: Duration) -> Result<RunOutput, String> {
                Ok(RunOutput { code: Some(0), stdout: self.0.clone(), ..Default::default() })
            }
        }
        assert_eq!(head_commit(&Prints(format!("{commit}\n")), "/r"), Ok(commit.clone()));
        for said in [&format!("https://me:s3cret@a.test/x\n{commit}\n"), "", &commit[..12]] {
            let git = Prints(said.to_owned());
            for error in [head_commit(&git, "/r").err(), has_commit(&git, "/r", &commit).err()] {
                assert_eq!(error.as_deref(), Some("git rev-parse gave no commit"), "{said}");
            }
        }

        /// A git that names an address in what it says of a failure.
        struct Says(&'static str, bool);
        impl HostRunner for Says {
            fn run(&self, _: &[&str], _: Option<&str>, _: Duration) -> Result<RunOutput, String> {
                let (code, stderr, truncated) = (Some(128), self.0.into(), self.1);
                Ok(RunOutput { code, stderr, truncated, ..Default::default() })
            }
        }
        for (said, cut) in
            [("https://me:s3cret@a.test/x", false), ("fatal: https://me:s3cret", true)]
        {
            let error = has_commit(&Says(said, cut), "/r", &commit).unwrap_err();
            assert!(!error.contains("s3cret"), "{error}");
        }
    }

    #[test]
    fn a_fingerprint_is_of_the_exact_address_and_gives_none_of_it_away() {
        let of = remote_fingerprint;
        assert_ne!(
            of("ssh://git@forge.test:2222/app.git"),
            of("ssh://git@forge.test:2223/app.git")
        );
        assert_ne!(of("https://forge.test/s3cret/app"), of("https://forge.test/other/app"));
        assert_eq!(of("https://me:s3cret@forge.test/app"), of("https://forge.test/app"));
        assert_ne!(of("/srv/app.git "), of("/srv/app.git"));
        assert!(!of("https://forge.test/s3cret/app?token=s3cret").contains("s3cret"));
    }

    #[test]
    fn worktrees_are_made_listed_and_removed_as_on_this_machine() {
        let (_dir, runner, remote) = fixture();
        let home = home_dir(&runner).unwrap();
        let repo = clone_dest(&home, "app");
        assert_eq!(ensure_clone(&runner, &remote, &repo), Ok(Cloned::New));

        // The remote moves on after the clone: a new branch starts from
        // where the remote is now, not from what the clone had.
        sh(
            &runner,
            &format!("{home}/seed"),
            "echo two > b.txt && git add b.txt && git commit -q -m two && git push -q ../remote.git main",
        );

        let made = create_worktree(
            &runner,
            &NewHostWorktree {
                repo: &repo,
                name: "feature",
                branch: None,
                use_existing_branch: false,
                start_from: None,
            },
        )
        .unwrap();
        assert_eq!(made.path, format!("{home}/tempest/worktrees/repos-app/feature"));
        assert_eq!(made.branch, "feature");
        assert_eq!(made.base.as_deref(), Some("origin/main"));
        assert!(made.warnings.is_empty(), "{:?}", made.warnings);
        assert!(Path::new(&made.path).join("b.txt").exists());

        // A branch only the remote has is checked out by its name.
        let topic = create_worktree(
            &runner,
            &NewHostWorktree {
                repo: &repo,
                name: "review",
                branch: Some("topic"),
                use_existing_branch: true,
                start_from: None,
            },
        )
        .unwrap();
        assert_eq!((topic.branch.as_str(), topic.base), ("topic", None));

        // The same name twice, or a bad one, is refused before git runs.
        let again = create_worktree(
            &runner,
            &NewHostWorktree {
                repo: &repo,
                name: "feature",
                branch: None,
                use_existing_branch: false,
                start_from: None,
            },
        );
        assert!(again.unwrap_err().contains("already something"));
        for name in ["", "a/b", "-x", "a b"] {
            let bad = NewHostWorktree {
                repo: &repo,
                name,
                branch: None,
                use_existing_branch: false,
                start_from: None,
            };
            assert!(create_worktree(&runner, &bad).is_err(), "{name:?}");
        }

        let listed = list_worktrees(&runner, &repo).unwrap();
        let names: Vec<(&str, Option<&str>)> =
            listed.worktrees.iter().map(|w| (w.path.as_str(), w.branch.as_deref())).collect();
        assert_eq!(
            names,
            vec![
                (repo.as_str(), Some("main")),
                (made.path.as_str(), Some("feature")),
                (topic.path.as_str(), Some("topic")),
            ]
        );

        // From inside a worktree, the repository is still the main checkout.
        let probe = probe_repo(&runner, &made.path).unwrap().unwrap();
        assert_eq!(
            (probe.main.as_str(), probe.toplevel.as_str()),
            (repo.as_str(), made.path.as_str())
        );
        assert_eq!(probe_repo(&runner, &home).unwrap(), None);

        // Uncommitted work stops a removal unless it is forced.
        sh(&runner, &made.path, "echo draft > c.txt");
        assert_eq!(uncommitted_count(&runner, &made.path), Ok(1));
        let feature_branch = BranchAt {
            name: "feature".into(),
            at: branch_target(&runner, &repo, "feature").unwrap().unwrap(),
        };
        assert!(
            remove_worktree(
                &runner,
                &repo,
                &made.path,
                HostRemoval::Unforced,
                Some(&feature_branch)
            )
            .is_err()
        );
        assert!(Path::new(&made.path).exists());
        assert_eq!(
            remove_worktree(&runner, &repo, &made.path, HostRemoval::Forced, Some(&feature_branch)),
            Ok(None)
        );
        assert!(!Path::new(&made.path).exists());
        let branches = git_ok(&runner, &repo, &["branch", "--list", "feature"], QUICK).unwrap();
        assert!(branches.trim().is_empty());

        // Never the main checkout, and never a folder that is not a worktree.
        assert!(remove_worktree(&runner, &repo, &repo, HostRemoval::Forced, None).is_err());
        assert!(remove_worktree(&runner, &repo, &home, HostRemoval::Forced, None).is_err());
    }

    /// Has a file saved once git has refused to remove a worktree unforced, before
    /// anything else is run.
    struct SavedAfterRefusal<'a>(&'a Scratch, String);

    impl HostRunner for SavedAfterRefusal<'_> {
        fn run(
            &self,
            argv: &[&str],
            cwd: Option<&str>,
            within: Duration,
        ) -> Result<RunOutput, String> {
            let out = self.0.run(argv, cwd, within)?;
            if argv.starts_with(&["git", "worktree", "remove", "--"]) && !out.succeeded() {
                std::fs::write(&self.1, "late\n").unwrap();
            }
            Ok(out)
        }
    }

    /// Pre-built `{remote.git/, app/, wt/}` where `wt` is a linked worktree of
    /// `app` containing the three test submodules (`libé one`, `deep/er/lib`,
    /// `own`), copied per case instead of re-cloning three submodules five times.
    struct SubmoduleWorktreeTemplate {
        _dir: tempfile::TempDir,
        root: std::path::PathBuf,
        root_str: String,
        rewrite: Vec<std::path::PathBuf>,
    }

    fn find_git_meta_paths(
        base: &Path,
        dir: &Path,
        needle: &[u8],
        out: &mut Vec<std::path::PathBuf>,
    ) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            let path = entry.path();
            if kind.is_dir() {
                find_git_meta_paths(base, &path, needle, out);
            } else if kind.is_file() {
                let rel = path.strip_prefix(base).unwrap();
                let in_git = rel.components().any(|c| {
                    let s = c.as_os_str();
                    s == ".git" || s == "remote.git"
                });
                if in_git
                    && let Ok(bytes) = std::fs::read(&path)
                    && bytes.windows(needle.len()).any(|w| w == needle)
                {
                    out.push(rel.to_path_buf());
                }
            }
        }
    }

    fn submodule_worktree_fixture() -> (tempfile::TempDir, Scratch, String, String) {
        static TEMPLATE: std::sync::OnceLock<SubmoduleWorktreeTemplate> =
            std::sync::OnceLock::new();
        let tpl = TEMPLATE.get_or_init(|| {
            let (dir, runner, remote) = fixture();
            let home = runner.home.clone();
            sh(&runner, &home, &format!("git clone -q {remote} app"));
            let repo = format!("{home}/app");
            let at = format!("{home}/wt");
            sh(&runner, &repo, &format!("git worktree add -q {at}"));
            assert_eq!(has_commits_only_in_submodules(&runner, &at), Ok(false), "without any");
            let add = "git -c protocol.file.allow=always submodule --quiet add";
            let script = format!(
                "{add} ../remote.git 'libé one' && {add} ../remote.git deep/er/lib && git clone -q {remote} own \
                 && git -c advice.addEmbeddedRepo=false add own && git commit -q -m submodules"
            );
            sh(&runner, &at, &script);
            assert_eq!(
                has_commits_only_in_submodules(&runner, &at),
                Ok(false),
                "as they were cloned"
            );
            let root = std::fs::canonicalize(dir.path()).unwrap();
            let root_str = root.to_str().unwrap().to_owned();
            let mut rewrite = Vec::new();
            find_git_meta_paths(&root, &root, root_str.as_bytes(), &mut rewrite);
            SubmoduleWorktreeTemplate { _dir: dir, root, root_str, rewrite }
        });
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        copy_dir_all(&tpl.root, &root);
        let root_str = root.to_str().unwrap().to_owned();
        for rel in &tpl.rewrite {
            let path = root.join(rel);
            let text = std::fs::read_to_string(&path).unwrap();
            std::fs::write(&path, text.replace(&tpl.root_str, &root_str)).unwrap();
        }
        let runner = Scratch { home: root_str.clone() };
        let repo = format!("{root_str}/app");
        let at = format!("{root_str}/wt");
        (dir, runner, repo, at)
    }

    #[test]
    fn what_archiving_a_worktree_would_lose_is_told() {
        let (_dir, runner, repo, at) = submodule_worktree_fixture();
        let look = |path: &str| work_to_lose(&runner, &repo, path, &[]);
        let clean = WorkToLose { at: at.clone(), changes: Ok(false), commits: false };
        assert_eq!(look(&at), Ok(clean.clone()));
        // By a link it is the one that the link leads to.
        let link = format!("{}/link", runner.home);
        std::os::unix::fs::symlink(&at, &link).unwrap();
        assert_eq!(look(&link), Ok(clean.clone()));

        std::fs::write(format!("{at}/new.txt"), "new\n").unwrap();
        assert_eq!(look(&at), Ok(WorkToLose { changes: Ok(true), ..clean.clone() }));
        std::fs::remove_file(format!("{at}/new.txt")).unwrap();
        sh(&runner, &format!("{at}/own"), "git commit -q --allow-empty -m only-here");
        assert_eq!(look(&at).map(|work| work.commits), Ok(true), "a commit that is nowhere else");

        // A folder in the sidebar that is in it, if only by a link.
        let cache = format!("{at}/cache");
        sh(&runner, &at, "mkdir cache");
        let kept = [format!("{link}/cache"), format!("{}/none", runner.home), repo.clone()];
        let kept: Vec<&str> = kept.iter().map(String::as_str).collect();
        let refused = work_to_lose(&runner, &repo, &at, &kept).unwrap_err();
        assert!(refused.contains("in Tempest's sidebar (cache)"), "{refused}");
        assert!(work_to_lose(&runner, &repo, &at, &kept[1..]).is_ok());
        // Only the folder above says that its name is a key.
        let key = format!("{}/X-Api-Key: orchid-pass", runner.home);
        sh(&runner, &runner.home, &format!("mkdir '{key}' && ln -s {cache} '{key}/orchid-pass'"));
        let by_key = format!("{key}/orchid-pass");
        let refused = work_to_lose(&runner, &repo, &at, &[&by_key]).unwrap_err();
        assert!(refused.contains("in Tempest's sidebar"), "{refused}");
        assert!(!refused.contains("orchid"), "{refused}");
        assert!(Path::new(&cache).exists());

        let refused = look(&repo).unwrap_err();
        assert!(refused.contains("the repository's own folder"), "{refused}");
        assert_eq!(look(&format!("{}/none", runner.home)).unwrap_err(), "the worktree is gone.");
    }

    #[test]
    fn a_worktree_that_holds_another_is_kept() {
        let (_dir, runner, remote) = fixture();
        let home = runner.home.clone();
        sh(&runner, &home, &format!("git clone -q {remote} app"));
        let (repo, at) = (format!("{home}/app"), format!("{home}/wt"));
        // Where git deletes it without a word.
        let inner = format!("{at}/.claude/worktrees/inner");
        let script = format!(
            "echo .claude/ >> .git/info/exclude && git worktree add -q {at} \
             && git worktree add -q {inner}"
        );
        sh(&runner, &repo, &script);
        sh(&runner, &inner, "echo work > work.txt");

        let refused = work_to_lose(&runner, &repo, &at, &[]).unwrap_err();
        assert!(refused.contains("holds other worktrees (inner)"), "{refused}");
        for removal in [HostRemoval::Unforced, HostRemoval::Forced] {
            let kept = remove_worktree(&runner, &repo, &at, removal, None).unwrap_err();
            assert!(kept.contains("holds other worktrees (inner)"), "{kept}");
        }
        assert!(Path::new(&inner).join("work.txt").exists());
        // A password in one name is not given away by another.
        for name in ["PASSWORD=orchid-4827", "orchid-4827"] {
            let script = format!("git worktree add -q --detach {at}/.claude/worktrees/{name}");
            sh(&runner, &repo, &script);
        }
        let refused = work_to_lose(&runner, &repo, &at, &[]).unwrap_err();
        assert!(refused.contains("inner") && !refused.contains("4827"), "{refused}");
        for name in ["PASSWORD=orchid-4827", "orchid-4827", "inner"] {
            let held = format!("{at}/.claude/worktrees/{name}");
            let removed = remove_worktree(&runner, &repo, &held, HostRemoval::Forced, None);
            assert_eq!(removed, Ok(None));
        }
        assert_eq!(remove_worktree(&runner, &repo, &at, HostRemoval::Unforced, None), Ok(None));
    }

    #[test]
    fn a_hosts_clock_is_compared_with_the_one_here() {
        struct Says(&'static str, i32);
        impl HostRunner for Says {
            fn run(&self, _: &[&str], _: Option<&str>, _: Duration) -> Result<RunOutput, String> {
                let stdout = self.0.to_owned();
                Ok(RunOutput { code: Some(self.1), stdout, ..Default::default() })
            }
        }
        let now = 1_800_000_000_500;
        assert_eq!(clock_ahead(&Says("1800000000\n", 0), now), Ok(499));
        assert_eq!(clock_ahead(&Says("1800000600\n", 0), now), Ok(600_499));
        assert_eq!(clock_ahead(&Says("1799999400\n", 0), now), Ok(-599_501));
        for says in [Says("", 0), Says("soon\n", 0), Says("1800000000\n", 1)] {
            assert!(clock_ahead(&says, now).is_err());
        }
        let (_dir, runner, _) = fixture();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
        let ahead = clock_ahead(&runner, now.as_millis() as u64).unwrap();
        assert!((0..20_000).contains(&ahead), "this machine's own: {ahead}");
    }

    #[test]
    fn a_submodules_commits_go_with_a_worktree_only_if_that_was_agreed_to() {
        let (_dir, runner, repo, at) = submodule_worktree_fixture();
        let commits = |at: &str| has_commits_only_in_submodules(&runner, at);
        let stash = "echo stashed > a.txt && git stash -q";

        for lib in ["libé one", "deep/er/lib", "own"] {
            let lib = format!("{at}/{lib}");
            sh(&runner, &lib, stash);
            // Which git does not count as a change.
            assert_eq!((uncommitted_count(&runner, &at), commits(&at)), (Ok(0), Ok(true)), "{lib}");
            sh(&runner, &lib, "git stash drop -q");
            assert_eq!(commits(&at), Ok(false), "{lib}");
        }
        // Git keeps one with submodules. Being told of changes is not being told
        // of what is stashed.
        sh(&runner, &format!("{at}/own"), stash);
        sh(&runner, &at, "echo draft > draft.txt");
        for removal in [
            HostRemoval::agreed(Some(false), Some(true)),
            HostRemoval::agreed(Some(true), Some(false)),
            HostRemoval::agreed(None, Some(false)),
        ] {
            assert!(remove_worktree(&runner, &repo, &at, removal, None).is_err(), "{removal:?}");
            assert_eq!(commits(&at), Ok(true));
        }
        for told in [Some(true), None] {
            assert_eq!(HostRemoval::agreed(Some(true), told), HostRemoval::Forced);
        }
        assert_eq!(remove_worktree(&runner, &repo, &at, HostRemoval::Forced, None), Ok(None));
        assert!(!Path::new(&at).exists());
    }

    #[test]
    fn a_submodules_stashed_or_late_or_unsure_removal_cases() {
        let stash = "echo stashed > a.txt && git stash -q";

        // Without changes, being told of what is stashed is enough. Git refuses to
        // delete a submodule at first.
        {
            let (_dir, runner, repo, at) = submodule_worktree_fixture();
            sh(&runner, &format!("{at}/own"), stash);
            let removal = HostRemoval::agreed(Some(false), Some(true));
            assert_eq!(remove_worktree(&runner, &repo, &at, removal, None), Ok(None));
            assert!(!Path::new(&at).exists());
        }

        // With nothing to lose it goes as well, unless something turns up.
        {
            let (_dir, runner, repo, at) = submodule_worktree_fixture();
            let removal = HostRemoval::agreed(Some(false), Some(false));
            let late = SavedAfterRefusal(&runner, format!("{at}/late.txt"));
            let kept = remove_worktree(&late, &repo, &at, removal, None).unwrap_err();
            assert!(kept.contains("uncommitted changes"), "{kept}");
            sh(&runner, &at, "rm late.txt");
            sh(&runner, &format!("{at}/own"), stash);
            let kept = remove_worktree(&runner, &repo, &at, removal, None).unwrap_err();
            assert!(kept.contains("commits or stashes"), "{kept}");
            sh(&runner, &format!("{at}/own"), "git stash drop -q");
            assert_eq!(remove_worktree(&runner, &repo, &at, removal, None), Ok(None));
            assert!(!Path::new(&at).exists());
        }

        // A file that is saved right after git refused was not agreed to be lost.
        {
            let (_dir, runner, repo, at) = submodule_worktree_fixture();
            sh(&runner, &format!("{at}/own"), stash);
            let removal = HostRemoval::agreed(Some(false), Some(true));
            let late = SavedAfterRefusal(&runner, format!("{at}/late.txt"));
            let kept = remove_worktree(&late, &repo, &at, removal, None).unwrap_err();
            assert!(kept.contains("uncommitted changes"), "{kept}");
            assert!(Path::new(&at).join("late.txt").exists());
        }

        // With none stashed, being told of the changes is enough.
        {
            let (_dir, runner, repo, at) = submodule_worktree_fixture();
            sh(&runner, &at, "echo draft > draft.txt");
            assert_eq!(
                remove_worktree(&runner, &repo, &at, HostRemoval::WithChanges, None),
                Ok(None)
            );
            assert!(!Path::new(&at).exists());
        }

        // What cannot be looked at is no "no", and keeps it.
        {
            let (_dir, runner, repo, at) = submodule_worktree_fixture();
            sh(&runner, &at, "echo draft > draft.txt && echo 'gitdir: /nowhere' > own/link");
            sh(&runner, &at, "mv own/.git gone && mv own/link own/.git");
            assert!(has_commits_only_in_submodules(&runner, &at).is_err());
            let removal = HostRemoval::WithChanges;
            assert!(remove_worktree(&runner, &repo, &at, removal, None).is_err());
            assert!(Path::new(&at).join("draft.txt").exists());
        }
    }

    #[test]
    fn host_submodule_scan_scrubs_credentials_from_reflogs_before_sending() {
        use std::sync::Mutex;

        struct Recording<'a> {
            inner: &'a Scratch,
            captured: Mutex<String>,
        }

        impl HostRunner for Recording<'_> {
            fn run(
                &self,
                argv: &[&str],
                cwd: Option<&str>,
                within: Duration,
            ) -> Result<RunOutput, String> {
                let out = self.inner.run(argv, cwd, within)?;
                self.captured.lock().unwrap().push_str(&out.stdout);
                self.captured.lock().unwrap().push_str(&out.stderr);
                Ok(out)
            }
        }

        let (_dir, runner, remote) = fixture();
        let home = runner.home.clone();
        let at = format!("{home}/task");
        sh(
            &runner,
            &home,
            &format!("git clone -q {remote} app && git -C app worktree add -q {at}"),
        );
        // Put credentials in commit subjects and reflog entries of both an
        // ignored clone and an ignored bare repository, plus a checkout from a
        // 40-hex branch name whose tip has a different object ID.
        let secret = "example-secret-token-98765";
        let hex_branch = "0123456789abcdef0123456789abcdef01234567";
        let setup = format!(
            "echo vendor/ > .gitignore && git add .gitignore && git commit -q -m ignore \
             && git clone -q {remote} vendor/lib \
             && git -C vendor/lib checkout -q -b {hex_branch} \
             && git -C vendor/lib commit -q --allow-empty -m 'retry https://alice:{secret}@git.example/repo' \
             && git -C vendor/lib checkout -q main \
             && git clone -q --bare {remote} vendor/cache.git \
             && mkdir -p vendor/cache.git/logs \
             && sha=$(git --git-dir vendor/cache.git rev-parse HEAD) \
             && printf '%s %s Alice <alice:{secret}@example.com> 1700000000 +0000\\tcommit: retry https://alice:{secret}@git.example/repo\\n' \"$sha\" \"$sha\" > vendor/cache.git/logs/HEAD"
        );
        sh(&runner, &at, &setup);

        let recording = Recording { inner: &runner, captured: Mutex::new(String::new()) };
        let work = submodule_work(&recording, &at).unwrap();
        assert_eq!(work, SubmoduleWork { commits: true, uncommitted: false });

        let stdout = recording.captured.lock().unwrap();
        assert!(!stdout.contains(secret), "secret leaked over host stdout: {stdout}");
        assert!(!stdout.contains("alice:"), "username leaked over host stdout: {stdout}");
        assert!(!stdout.contains("Alice"), "author name leaked over host stdout: {stdout}");
        assert!(!stdout.contains(hex_branch), "hex branch name leaked over host stdout: {stdout}");
    }

    #[test]
    fn host_submodule_scan_scrubs_pull_stderr_reftable_and_damaged_entries() {
        use std::sync::Mutex;

        struct Recording<'a> {
            inner: &'a Scratch,
            stdout: Mutex<String>,
            stderr: Mutex<String>,
        }

        impl HostRunner for Recording<'_> {
            fn run(
                &self,
                argv: &[&str],
                cwd: Option<&str>,
                within: Duration,
            ) -> Result<RunOutput, String> {
                let out = self.inner.run(argv, cwd, within)?;
                self.stdout.lock().unwrap().push_str(&out.stdout);
                self.stderr.lock().unwrap().push_str(&out.stderr);
                Ok(out)
            }
        }

        let (_dir, runner, remote) = fixture();
        let home = runner.home.clone();
        let secret = "pull-secret-token-54321";

        // 1. Fast-forward `git pull https://alice:secret@...` reflog entry in an
        //    ignored repo does not leak credentials over stdout/stderr and still
        //    counts as only moving HEAD (no own commits).
        let at_pull = format!("{home}/task-pull");
        sh(
            &runner,
            &home,
            &format!("git clone -q {remote} app && git -C app worktree add -q {at_pull}"),
        );
        sh(
            &runner,
            &at_pull,
            &format!(
                "echo vendor/ > .gitignore && git add .gitignore && git commit -q -m ignore \
                 && git clone -q {remote} vendor/lib \
                 && sha=$(git -C vendor/lib rev-parse HEAD) \
                 && printf '%s %s Alice <alice:{secret}@example.com> 1700000000 +0000\\tpull https://alice:{secret}@git.example/repo main: Fast-forward\\n' \"$sha\" \"$sha\" >> vendor/lib/.git/logs/HEAD"
            ),
        );
        let rec_pull = Recording {
            inner: &runner,
            stdout: Mutex::new(String::new()),
            stderr: Mutex::new(String::new()),
        };
        assert_eq!(
            submodule_work(&rec_pull, &at_pull).unwrap(),
            SubmoduleWork { commits: false, uncommitted: false }
        );
        for (stream, text) in [
            ("stdout", rec_pull.stdout.lock().unwrap()),
            ("stderr", rec_pull.stderr.lock().unwrap()),
        ] {
            assert!(!text.contains(secret), "secret leaked over host {stream}: {text}");
            assert!(!text.contains("alice:"), "username leaked over host {stream}: {text}");
        }

        // 2. Failing clean filter in an ignored repository does not transmit
        //    credentials over host stderr.
        let at_err = format!("{home}/task-err");
        sh(&runner, &home, &format!("git -C app worktree add -q {at_err}"));
        sh(
            &runner,
            &at_err,
            &format!(
                "echo vendor/ > .gitignore && git add .gitignore && git commit -q -m ignore \
                 && git clone -q {remote} vendor/lib \
                 && echo '*.txt filter=fail' > vendor/lib/.gitattributes \
                 && git -C vendor/lib config filter.fail.required true \
                 && git -C vendor/lib config filter.fail.clean 'echo cannot reach https://alice:{secret}@git.example/repo >&2; exit 1' \
                 && echo two > vendor/lib/a.txt"
            ),
        );
        let rec_err = Recording {
            inner: &runner,
            stdout: Mutex::new(String::new()),
            stderr: Mutex::new(String::new()),
        };
        assert!(submodule_work(&rec_err, &at_err).is_err());
        let err_stdout = rec_err.stdout.lock().unwrap();
        let err_stderr = rec_err.stderr.lock().unwrap();
        assert!(!err_stdout.contains(secret), "secret leaked over host stdout: {err_stdout}");
        assert!(!err_stderr.contains(secret), "secret leaked over host stderr: {err_stderr}");
        assert!(err_stderr.is_empty(), "expected suppressed host stderr, got: {err_stderr}");

        // 3. Reftable repositories scrub commit subjects, pull entries,
        //    64-hex branch names, per-ref `gc.<ref>.reflogExpireUnreachable`
        //    config keys, and invalid expiry-date diagnostics without leaking
        //    anything over stdout or stderr.
        let git_help = std::process::Command::new("git").args(["init", "-h"]).output().unwrap();
        let help_text =
            String::from_utf8_lossy(&[git_help.stdout, git_help.stderr].concat()).into_owned();
        if help_text.contains("--ref-format") {
            let at_ref = format!("{home}/task-reftable");
            let hex64 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
            let private_ref = "refs/heads/private-acquisition";
            sh(&runner, &home, &format!("git -C app worktree add -q {at_ref}"));
            sh(
                &runner,
                &at_ref,
                &format!(
                    "echo vendor/ > .gitignore && git add .gitignore && git commit -q -m ignore \
                     && git clone -q --ref-format=reftable {remote} vendor/rt \
                     && git -C vendor/rt config 'gc.{private_ref}.reflogExpireUnreachable' 7.days \
                     && git -C vendor/rt checkout -q -b {hex64} \
                     && git -C vendor/rt commit -q --allow-empty -m 'push https://alice:{secret}@git.example/repo' \
                     && git -C vendor/rt checkout -q main"
                ),
            );
            let rec_ref = Recording {
                inner: &runner,
                stdout: Mutex::new(String::new()),
                stderr: Mutex::new(String::new()),
            };
            assert_eq!(
                submodule_work(&rec_ref, &at_ref).unwrap(),
                SubmoduleWork { commits: true, uncommitted: false }
            );
            for (stream, text) in [
                ("stdout", rec_ref.stdout.lock().unwrap()),
                ("stderr", rec_ref.stderr.lock().unwrap()),
            ] {
                assert!(!text.contains(secret), "reftable secret leaked on {stream}: {text}");
                assert!(!text.contains("alice:"), "reftable user leaked on {stream}: {text}");
                assert!(!text.contains(hex64), "reftable 64-hex branch leaked on {stream}: {text}");
                assert!(
                    !text.contains("private-acquisition"),
                    "reftable per-ref config key leaked on {stream}: {text}"
                );
            }
            assert!(rec_ref.stderr.lock().unwrap().is_empty());

            // An invalid `gc.reflogExpireUnreachable` containing credentials
            // does not leak over SSH stderr (and still falls back safely).
            let at_bad_exp = format!("{home}/task-reftable-bad-expiry");
            sh(&runner, &home, &format!("git -C app worktree add -q {at_bad_exp}"));
            sh(
                &runner,
                &at_bad_exp,
                &format!(
                    "echo vendor/ > .gitignore && git add .gitignore && git commit -q -m ignore \
                     && git clone -q --ref-format=reftable {remote} vendor/rt \
                     && git -C vendor/rt config gc.reflogExpireUnreachable 'https://alice:{secret}@git.example/repo'"
                ),
            );
            let rec_bad_exp = Recording {
                inner: &runner,
                stdout: Mutex::new(String::new()),
                stderr: Mutex::new(String::new()),
            };
            assert_eq!(
                submodule_work(&rec_bad_exp, &at_bad_exp).unwrap(),
                SubmoduleWork { commits: false, uncommitted: false }
            );
            let bad_exp_stdout = rec_bad_exp.stdout.lock().unwrap();
            let bad_exp_stderr = rec_bad_exp.stderr.lock().unwrap();
            assert!(!bad_exp_stdout.contains(secret), "secret leaked on stdout: {bad_exp_stdout}");
            assert!(!bad_exp_stderr.contains(secret), "secret leaked on stderr: {bad_exp_stderr}");
            assert!(bad_exp_stderr.is_empty(), "expected suppressed stderr, got: {bad_exp_stderr}");
        }

        // 3b. Follow-up `git rev-list` failures suppress raw host stderr too.
        let at_revlist = format!("{home}/task-revlist-err");
        sh(&runner, &home, &format!("git -C app worktree add -q {at_revlist}"));
        sh(
            &runner,
            &at_revlist,
            &format!(
                "echo vendor/ > .gitignore && git add .gitignore && git commit -q -m ignore \
                 && git clone -q {remote} vendor/lib \
                 && git -C vendor/lib checkout -q -b broken \
                 && git -C vendor/lib commit -q --allow-empty -m lost \
                 && lost=$(git -C vendor/lib rev-parse HEAD) \
                 && git -C vendor/lib checkout -q main \
                 && rm -f \"vendor/lib/.git/objects/$(echo $lost | sed 's|^..|&/|')\""
            ),
        );
        let rec_revlist = Recording {
            inner: &runner,
            stdout: Mutex::new(String::new()),
            stderr: Mutex::new(String::new()),
        };
        assert!(submodule_work(&rec_revlist, &at_revlist).is_err());
        assert!(
            rec_revlist.stderr.lock().unwrap().is_empty(),
            "expected suppressed rev-list stderr, got: {}",
            rec_revlist.stderr.lock().unwrap()
        );

        // 4. `scrub_reflog` rejects non-OID field 1 without leaking it and only
        //    preserves `moving from <oid>` when it matches the immediately
        //    preceding entry (so a hex branch named after an earlier discarded
        //    commit is masked instead of echoed).
        let scrub_reflog_only = SUBMODULES_SCRIPT_BODY
            .split_once("scrub_reflog() {")
            .and_then(|(_, rest)| rest.split_once("\nhead_log() {"))
            .map(|(body, _)| format!("scrub_reflog() {{{body}\nscrub_reflog"))
            .unwrap();
        let a = "a1".repeat(20);
        let b = "b2".repeat(20);
        let c = "c3".repeat(20);
        let masked = "f".repeat(40);
        let input = format!(
            "https://alice:{secret}@git.example/repo\tHEAD@{{1700000003}}\tcommit: bad\n\
             {a}\tHEAD@{{1700000002}}\tcheckout: moving from {b} to main\n\
             {c}\tHEAD@{{1700000001}}\tcheckout: moving from {b} to {c}\n\
             {b}\tHEAD@{{1700000000}}\tcommit: https://alice:{secret}@git.example/repo\n"
        );
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", &scrub_reflog_only])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write as _;
                child.stdin.take().unwrap().write_all(input.as_bytes())?;
                child.wait_with_output()
            })
            .unwrap();
        assert!(out.status.success());
        let scrubbed = String::from_utf8(out.stdout).unwrap();
        assert!(!scrubbed.contains(secret), "secret leaked from scrub_reflog: {scrubbed}");
        assert!(!scrubbed.contains("alice:"), "user leaked from scrub_reflog: {scrubbed}");
        let lines: Vec<&str> = scrubbed.lines().collect();
        assert_eq!(lines[0], "damaged");
        assert_eq!(lines[1], format!("{a}\tHEAD@{{1700000002}}\tcheckout: moving from {masked}"));
        assert_eq!(lines[2], format!("{c}\tHEAD@{{1700000001}}\tcheckout: moving from {b}"));
        assert_eq!(lines[3], format!("{b}\tHEAD@{{1700000000}}\tcommit: "));
    }

    #[test]
    fn a_stash_in_a_repository_that_is_ignored_keeps_a_clean_worktree() {
        let (_dir, runner, remote) = fixture();
        let home = runner.home.clone();
        let (repo, at) = (format!("{home}/app"), format!("{home}/task"));
        sh(
            &runner,
            &home,
            &format!("git clone -q {remote} app && git -C app worktree add -q {at}"),
        );
        let script = format!(
            "git clone -q {remote} in/own && echo in/ > .gitignore && git add . \
             && git commit -q -m ignore && cd in/own && echo stashed > a.txt && git stash -q"
        );
        sh(&runner, &at, &script);
        let look =
            || (uncommitted_count(&runner, &at), has_commits_only_in_submodules(&runner, &at));
        assert_eq!(look(), (Ok(0), Ok(true)));

        // Git itself would delete it, and unforced.
        let remove = |removal| remove_worktree(&runner, &repo, &at, removal, None);
        for changes in [Some(false), Some(true), None] {
            let kept = remove(HostRemoval::agreed(changes, Some(false))).unwrap_err();
            assert!(kept.contains("commits or stashes"), "{changes:?}: {kept}");
        }
        // Being told of it is not being told of changes, also of those that the
        // settings there hide.
        sh(&runner, &at, "git config status.showUntrackedFiles no && echo draft > draft.txt");
        assert_eq!(look(), (Ok(1), Ok(true)));
        for told in [Some(true), None] {
            let kept = remove(HostRemoval::agreed(Some(false), told)).unwrap_err();
            assert!(kept.contains("uncommitted changes"), "{told:?}: {kept}");
        }
        sh(&runner, &at, "rm draft.txt");
        assert_eq!(remove(HostRemoval::agreed(Some(false), Some(true))), Ok(None));
        assert!(!Path::new(&at).exists());

        // An uncommitted edit in an ignored repository blocks unforced removal
        // and WithCommits (agreeing to lose only a stash does not lose the edit).
        let at_edit = format!("{home}/task-edit");
        sh(&runner, &home, &format!("git -C app worktree add -q {at_edit}"));
        sh(&runner, &at_edit, &script);
        sh(&runner, &format!("{at_edit}/in/own"), "echo edit >> a.txt");
        assert_eq!(uncommitted_count(&runner, &at_edit), Ok(0));
        assert_eq!(
            submodule_work(&runner, &at_edit),
            Ok(SubmoduleWork { commits: true, uncommitted: true })
        );
        let remove_edit = |removal| remove_worktree(&runner, &repo, &at_edit, removal, None);
        for removal in [HostRemoval::Unforced, HostRemoval::WithCommits] {
            let kept = remove_edit(removal).unwrap_err();
            assert!(kept.contains("uncommitted changes"), "{removal:?}: {kept}");
        }
        let kept = remove_edit(HostRemoval::WithChanges).unwrap_err();
        assert!(kept.contains("commits or stashes"), "{kept}");
        assert!(Path::new(&at_edit).join("in/own/a.txt").exists());
        assert_eq!(remove_edit(HostRemoval::Forced), Ok(None));
        assert!(!Path::new(&at_edit).exists());
    }

    /// Not every filesystem has such names, so what a host with one says is made up.
    #[test]
    fn a_submodule_whose_folder_is_not_utf8_cannot_be_looked_at() {
        struct Says(&'static [u8]);
        impl HostRunner for Says {
            fn run(
                &self,
                argv: &[&str],
                _cwd: Option<&str>,
                _within: Duration,
            ) -> Result<RunOutput, String> {
                let stdout = if argv[0] == "/bin/sh" && argv.get(4) != Some(&"--git-dir") {
                    self.0
                } else {
                    b""
                };
                Ok(RunOutput {
                    code: Some(0),
                    stdout: String::from_utf8_lossy(stdout).into_owned(),
                    stdout_lossy: std::str::from_utf8(stdout).is_err(),
                    ..RunOutput::default()
                })
            }
        }
        let look = |says| has_commits_only_in_submodules(&Says(says), "/wt");
        // Beside one that is called what the first looks like once decoded.
        let both = b"G/wt/a\xff/.git\0H\0L\0G/wt/a\xef\xbf\xbd/.git\0H\0L\0.\0";
        assert!(look(both).is_err());
        // Its repository can be called something else than where it is checked out.
        assert!(look(b"S1 0\ta\xff\0G/repo/modules/a\0H\0L\0.\0").is_err());
        assert_eq!(look(b"G/wt/a\xef\xbf\xbd/.git\0H\0L\0.\0"), Ok(false));
        // A log with nothing but a NUL and an `L` in it.
        assert!(look(b"G/wt/a/.git\0H\0L\0L\0.\0").is_err());
        // A forged `U` record followed by worktree head metadata is rejected.
        assert!(look(b"G/wt/a/.git\0H\0L\0U\0H\0L\0.\0").is_err());
        // What a commit is called does not matter.
        let line = format!("{:040} {:040} t <t@e> 1 +0000\tcommit: ", 0, 1);
        let one = [b"G/wt/a/.git\0H\0L", line.as_bytes(), b"\xff\n\0.\0"].concat();
        assert_eq!(look(one.leak()), Ok(false));
    }

    #[test]
    fn a_worktree_goes_where_it_was_looked_for_whatever_the_repository_is_called() {
        let (_dir, runner, remote) = fixture();
        let home = home_dir(&runner).unwrap();
        let repo = clone_dest(&home, "app ");
        ensure_clone(&runner, &remote, &repo).unwrap();
        // Another repository's, called the same but for the space.
        let others = worktree_dest(&home, &clone_dest(&home, "app"), "task");
        let beside = Path::new(&others).parent().unwrap();
        std::fs::create_dir_all(beside).unwrap();
        let new = NewHostWorktree {
            repo: &repo,
            name: "task",
            branch: None,
            use_existing_branch: false,
            start_from: None,
        };
        let made = create_worktree(&runner, &new).unwrap();
        assert_eq!(made.path, worktree_dest(&home, &repo, "task"));
        assert!(Path::new(&made.path).join("a.txt").exists() && !Path::new(&others).exists());
        assert!(beside.is_dir());
    }

    #[test]
    fn a_remote_that_cannot_be_fetched_is_a_warning() {
        let (_dir, runner, remote) = fixture();
        let home = home_dir(&runner).unwrap();
        let repo = clone_dest(&home, "app");
        ensure_clone(&runner, &remote, &repo).unwrap();
        sh(&runner, &home, "mv remote.git elsewhere.git");
        let made = create_worktree(
            &runner,
            &NewHostWorktree {
                repo: &repo,
                name: "offline",
                branch: None,
                use_existing_branch: false,
                start_from: None,
            },
        )
        .unwrap();
        assert_eq!(made.warnings.len(), 1);
        assert!(Path::new(&made.path).join("a.txt").exists());
    }

    #[test]
    fn a_new_branch_starts_from_the_one_named_as_the_remote_has_it() {
        let (_dir, runner, remote) = fixture();
        let repo = clone_dest(&home_dir(&runner).unwrap(), "app");
        ensure_clone(&runner, &remote, &repo).unwrap();
        let make = |name: &str, start_from: &str| {
            create_worktree(
                &runner,
                &NewHostWorktree {
                    repo: &repo,
                    name,
                    branch: None,
                    use_existing_branch: false,
                    start_from: Some(start_from),
                },
            )
        };
        let at = |rev: &str| git_ok(&runner, &repo, &["rev-parse", rev], QUICK).unwrap();
        let made = make("one", "topic").unwrap();
        assert_eq!((made.branch.as_str(), made.base.as_deref()), ("one", Some("origin/topic")));
        assert_eq!(at("one"), at("origin/topic"));
        // One the clone itself has out can be started from too.
        assert_eq!(make("two", "main").unwrap().base.as_deref(), Some("origin/main"));
        // One only the clone has is not what was asked for.
        sh(&runner, &repo, "git branch kept origin/topic");
        for name in ["kept", "unpushed"] {
            assert!(make("four", name).unwrap_err().contains("Push it first"), "{name}");
        }
        assert!(make("five", "--all").is_err());
        // A clone made by hand can call the remote something else.
        sh(&runner, &repo, "git remote rename origin upstream");
        assert_eq!(make("six", "topic").unwrap().base.as_deref(), Some("upstream/topic"));
        // Whether it was pushed is not known when the remote cannot be asked.
        for remote in ["upstream", "origin"] {
            sh(&runner, &repo, &format!("git remote set-url {remote} /nowhere/app.git"));
            let why = make("seven", "later").unwrap_err();
            assert!(why.contains("could not be fetched") && !why.contains("Push it"), "{why}");
            assert!(why.contains("does not appear to be a git repository"), "{why}");
            if remote == "upstream" {
                sh(&runner, &repo, "git remote rename upstream origin");
            }
        }
        let listed = list_worktrees(&runner, &repo).unwrap().worktrees;
        assert_eq!(listed.len(), 4, "{listed:?}");
    }

    #[test]
    fn an_agent_on_a_host_is_told_that_a_jujutsu_repository_is_a_git_one_there() {
        let said = |vcs, prompt: &str| prompt_on_host(vcs, prompt.to_owned());
        assert_eq!(said(VcsType::Git, "Fix it"), "Fix it");
        assert_eq!(said(VcsType::Jj, "Fix it"), format!("Fix it\n\n{GIT_NOT_JJ}"));
        assert_eq!(said(VcsType::Jj, "/review 12"), "/review 12");
        assert_eq!(said(VcsType::Jj, "/review src/a.rs"), "/review src/a.rs");
        let path = "/src/parser.rs panics";
        assert_eq!(said(VcsType::Jj, path), format!("{path}\n\n{GIT_NOT_JJ}"));
        let once = said(VcsType::Jj, "Fix it");
        assert_eq!(said(VcsType::Jj, &once), once);
        assert_eq!(said(VcsType::Jj, " "), " ");
    }

    #[test]
    fn a_prepare_script_runs_in_the_worktree_and_its_failure_is_told() {
        let (_dir, runner, remote) = fixture();
        let home = home_dir(&runner).unwrap();
        let repo = clone_dest(&home, "app");
        ensure_clone(&runner, &remote, &repo).unwrap();
        assert_eq!(run_prepare_script(&runner, "pwd > prepared.txt", &repo), Ok(None));
        let wrote = std::fs::read_to_string(Path::new(&repo).join("prepared.txt")).unwrap();
        assert_eq!(wrote.trim(), repo);
        let failed = run_prepare_script(&runner, "echo no; exit 3", &repo).unwrap().unwrap();
        assert!(failed.contains("exit 3") && failed.contains("no"), "{failed}");
    }

    #[test]
    fn a_failed_prepare_script_shows_no_sign_in_from_what_it_said() {
        let (_dir, runner, _remote) = fixture();
        let home = home_dir(&runner).unwrap();
        let script = "echo installing; \
                      echo \"no access to 'https://build:s3cret@forge.test/app.git/'\" >&2; exit 1";
        assert_eq!(
            run_prepare_script(&runner, script, &home).unwrap().unwrap(),
            "Prepare script failed (exit 1):\ninstalling\n\
             no access to 'https://…@forge.test/app.git/'"
        );
        // One it wrote partly to stderr and partly to stdout, or as JSON has it.
        let script = r#"printf 'no https://build:' >&2; echo s3cret@forge.test/app.git
            printf '%s\n' '{"url":"https:\/\/build:s3cret@forge.test\/app.git"}' >&2; exit 1"#;
        assert_eq!(
            run_prepare_script(&runner, script, &home).unwrap().unwrap(),
            "Prepare script failed (exit 1):\nno https://…@forge.test/app.git\n\
             {\"url\":\"https://…@forge.test/app.git\"}"
        );
        // A later `@` that starts a word (like a scoped package) keeps the error text.
        let script = "echo 'GET https://registry.example/pkg returned 403 while installing @team/tool' >&2; exit 1";
        assert_eq!(
            run_prepare_script(&runner, script, &home).unwrap().unwrap(),
            "Prepare script failed (exit 1):\n\
             GET https://registry.example/pkg returned 403 while installing @team/tool"
        );
        // Non-address secrets (verbose Authorization headers, `set -x` / `env`
        // assignments) are also redacted on SSH hosts.
        let script = "echo '> Authorization: Bearer demo-token-12345' >&2; \
                      echo 'NPM_TOKEN=demo-token-12345' >&2; exit 1";
        assert_eq!(
            run_prepare_script(&runner, script, &home).unwrap().unwrap(),
            "Prepare script failed (exit 1):\n\
             > Authorization: Bearer …\n\
             NPM_TOKEN=…"
        );

        // An address over ssh before it does not keep a query from being hidden.
        // After one, another's query does not hide where the last leads.
        for (said, shown) in [
            (
                r#"{"a":"ssh:\/\/a.test","b":"https://b.test/?key=a@s3cret"}"#,
                r#"{"a":"ssh://…@…"}"#,
            ),
            (
                r#"{"a":"ssh:\/\/a.test","b":"https://git@b.test/app?key=s3cret"}"#,
                r#"{"a":"ssh://…@b.test/app?…"}"#,
            ),
            (r"ssh:\/\/a.test or https://git@b.test/?key=s3cret", "ssh://…@b.test/?…"),
            (
                r#"{"a":"ssh://a.test","b":"https://b.test/?v=1","c":"https://git@c.test/?k=s3cret"}"#,
                r#"{"a":"ssh://…@c.test/?…"}"#,
            ),
            (
                r#"{"a":"ssh://a.test","b":"https://b.test/?v=1","c":"ssh://git@c.test/app"}"#,
                r#"{"a":"ssh://…@c.test/app"}"#,
            ),
            ("ssh://a.test,https://b.test,ssh://deploy1234@c.test/app", "ssh://…@c.test/app"),
            // One in the query of another is a part of that.
            (r#""https://a.test/?args=["b","ssh://git@s3cret"]""#, r#""https://…@…"]""#),
            ("ssh://a.test,https://b.test/?next=ssh://git@s3cret", "ssh://…@…"),
            (r#"ssh://a.test,https://b.test/?args=["b","ssh://git@s3cret"]"#, r#"ssh://…@…"]"#),
            (
                r#"["ssh://a.test","https://b.test/?args=[\"b\",\"ssh://git@s3cret\"]"]"#,
                r#"["ssh://…@…"]"]"#,
            ),
            (
                "<a>ssh://a.test</a><b>https://b.test</b><c>why?</c><d>ssh://git@d.test/app</d>",
                "<a>ssh://…@d.test/app</d>",
            ),
            ("<a>ssh://a.test</a><b>https://b.test/?k=a@s3cret</b>", "<a>ssh://…@…</b>"),
            (
                "<a>ssh://a.test</a><b>https://b.test/?next=<i>ssh://git</i>@s3cret</b>",
                "<a>ssh://…@…</b>",
            ),
            // A `?` in the path of one over ssh is not a query of the one before.
            (
                "ssh://a.test,https://b.test,ssh://c.test/build?linux@release.git",
                "ssh://…@release.git",
            ),
            (
                r#"{"a":"ssh://a.test","b":"https://b.test/?next=ssh://git@s3cret"}"#,
                r#"{"a":"ssh://…@…"}"#,
            ),
            ("ssh://a.test,https://b.test/abc12345678901234@s3cret/t", "ssh://…@…/t"),
            // However short it is.
            (r"ssh://a.test https:\/\/b.test/abc12345678901234@s3/t", "ssh://…@…/t"),
            (r"https://a.test https:\/\/b.test/?pin=@123", "https://…@…"),
            (r"https://a.test https:\/\/b.test/?pin=@1", "https://…@…"),
            (r"https://a.test https:\/\/b.test/?pin=@……", "https://…@…"),
            ("https://a.test/?b=\"x://c@s3cret", "https://…@…"),
            ("https://a.test/?b=<ssh://c@s3cret", "https://…@…"),
            // Single-slash addresses with JSON-escaped slashes.
            (r"/srv/https:\/alice:s3cret@example.test\/app", "/srv/https:/…@example.test/app"),
            (r"/srv/https:\/example.test\/app?token=t0k3n", "/srv/https:/example.test/app?…"),
            (r"/srv/https:\/a.test\/b", r"/srv/https:\/a.test\/b"),
            (r"C:\/Users\/a1b2c3d4e5f6a7b8c9d0\/app", r"C:\/Users\/a1b2c3d4e5f6a7b8c9d0\/app"),
            (
                r"GET https:\/\/registry.example\/pkg returned 403 while installing @team/tool",
                r"GET https:\/\/registry.example\/pkg returned 403 while installing @team/tool",
            ),
            (
                r"GET https:\/\/me:s3cret@registry.example\/pkg returned 403 while installing @team/tool",
                "GET https://…@registry.example/pkg returned 403 while installing @team/tool",
            ),
            (
                r"GET https:\/\/registry.example\/pkg?token=t0k3n returned 403 while installing @team/tool",
                "GET https://registry.example/pkg?… returned 403 while installing @team/tool",
            ),
            (
                r"GET https:\/\/a.test\/pkg @foo/https:\/\/me:s3cret@b.test\/x",
                "GET https://…@b.test/x",
            ),
        ] {
            assert_eq!(without_secrets_in_output(said), shown, "{said}");
        }

        // Standalone paths: addresses do not stop at spaces, quotes, brackets or line breaks.
        for (path, shown) in [
            ("/srv/https://s3cret @example.test/app", "/srv/https://…@example.test/app"),
            (
                "/srv/https://example.test/my team/repo?token=t0k3n",
                "/srv/https://example.test/my team/repo?…",
            ),
            (
                "/srv/https:/alice:s3cret@example.test/my team/repo?token=t0k3n",
                "/srv/https:/…@example.test/my team/repo?…",
            ),
            (
                "/srv/https://example.test/my \"team\"/repo?token=t0k3n",
                "/srv/https://example.test/my \"team\"/repo?…",
            ),
            ("/srv/https://example.test/my team/app?user=a@s3 cret", "/srv/https://…@…"),
            ("/srv/https://example.test/my team/a1b2c3d4@e5f6a7b8/app", "/srv/https://…@…/app"),
            ("/srv/https://example.test/app\n?token=t0k3n", "/srv/https://example.test/app\n?…"),
            ("/srv/https://alice:s3cret\n@example.test/app", "/srv/https://…@example.test/app"),
            (
                r"/srv/https:\/example.test\/my team\/app?token=t0k3n",
                "/srv/https:/example.test/my team/app?…",
            ),
            (
                "ssh:///srv/https://example.test/my team/repo?token=t0k3n",
                "ssh:///srv/https://example.test/my team/repo?…",
            ),
            (
                "ssh://box/srv/my team/a1b2c3d4e5f6a7b8c9d0/app",
                "ssh://box/srv/my team/a1b2c3d4e5f6a7b8c9d0/app",
            ),
            (
                "C:/Users/my name/a1b2c3d4e5f6a7b8c9d0/app",
                "C:/Users/my name/a1b2c3d4e5f6a7b8c9d0/app",
            ),
            (r"C:\srv\app", r"C:\srv\app"),
        ] {
            assert_eq!(without_secrets_in_path(path), shown, "{path}");
        }

        /// A machine that kept only the start of what the script wrote.
        struct CutOff;
        impl HostRunner for CutOff {
            fn run(&self, _: &[&str], _: Option<&str>, _: Duration) -> Result<RunOutput, String> {
                Ok(RunOutput {
                    code: Some(1),
                    stdout: "installing\nfrom https://build:s3cr".into(),
                    stderr: "https://build:s3".into(),
                    truncated: true,
                    ..Default::default()
                })
            }
        }
        assert_eq!(
            run_prepare_script(&CutOff, "make", &home).unwrap().unwrap(),
            "Prepare script failed (exit 1):\ninstalling"
        );
    }

    #[test]
    fn a_prepare_script_runner_error_is_redacted_for_direct_callers() {
        struct TransportErr(&'static str);
        impl HostRunner for TransportErr {
            fn run(&self, _: &[&str], _: Option<&str>, _: Duration) -> Result<RunOutput, String> {
                Err(self.0.to_owned())
            }
        }

        let runner = TransportErr(
            "transport failed: NPM_TOKEN=sample-value-12345\n\
             Authorization: Bearer demo-bearer-67890\n\
             https:\\/\\/build:s3cret@forge.test\\/app.git?token=t0k3n",
        );

        let err = run_prepare_script(&runner, "make", "/tmp").unwrap_err();
        assert_eq!(
            err,
            "transport failed: NPM_TOKEN=…\n\
             Authorization: Bearer …\n\
             https://…@forge.test/app.git?…"
        );

        let (collecting_err, secrets) =
            run_prepare_script_collecting(&runner, "make", "/tmp").unwrap_err();
        assert_eq!(collecting_err, err);
        assert_eq!(
            crate::redact::without_secrets_in_output_with_extra(
                "launch failed: sample-value-12345 and demo-bearer-67890",
                &secrets,
            ),
            "launch failed: … and …"
        );

        assert_eq!(
            prepare_worktree(&runner, "make", "/tmp"),
            Some(format!("The prepare script could not be run: {err}"))
        );
    }

    #[test]
    fn a_prepare_script_runner_that_redacts_in_run_keeps_secrets_via_run_collecting() {
        struct PreRedactingRunner(&'static str);
        impl HostRunner for PreRedactingRunner {
            fn run(&self, _: &[&str], _: Option<&str>, _: Duration) -> Result<RunOutput, String> {
                Err(without_secrets(self.0))
            }

            fn run_collecting(
                &self,
                _: &[&str],
                _: Option<&str>,
                _: Duration,
            ) -> Result<RunOutput, (String, CollectedSecrets)> {
                Err(without_secrets_in_output_collecting(self.0))
            }
        }

        let runner = PreRedactingRunner("box: NPM_TOKEN=sample-value-12345");
        let (err, secrets) = run_prepare_script_collecting(&runner, "make", "/tmp").unwrap_err();
        assert_eq!(err, "box: NPM_TOKEN=…");
        assert_eq!(
            crate::redact::without_secrets_in_output_with_extra(
                "launch failed: sample-value-12345",
                &secrets,
            ),
            "launch failed: …"
        );

        // Even if a custom `run_collecting` forgets to redact its error,
        // `run_prepare_script_collecting` still redacts it and collects secrets.
        struct UnredactedCollecting(&'static str);
        impl HostRunner for UnredactedCollecting {
            fn run(&self, _: &[&str], _: Option<&str>, _: Duration) -> Result<RunOutput, String> {
                Err(self.0.to_owned())
            }

            fn run_collecting(
                &self,
                _: &[&str],
                _: Option<&str>,
                _: Duration,
            ) -> Result<RunOutput, (String, CollectedSecrets)> {
                Err((self.0.to_owned(), CollectedSecrets::default()))
            }
        }

        let raw = UnredactedCollecting("box: NPM_TOKEN=raw-secret-67890");
        let (err, secrets) = run_prepare_script_collecting(&raw, "make", "/tmp").unwrap_err();
        assert_eq!(err, "box: NPM_TOKEN=…");
        assert_eq!(
            crate::redact::without_secrets_in_output_with_extra(
                "launch failed: raw-secret-67890",
                &secrets,
            ),
            "launch failed: …"
        );
    }

    #[test]
    fn a_worktree_is_started_where_the_repository_is_not_yet() {
        let (_dir, runner, _remote) = fixture();
        let home = home_dir(&runner).unwrap();
        // A remote with an address both machines would know it by.
        sh(&runner, &home, "mkdir -p srv && mv remote.git srv/app.git");
        let origin = format!("file://{home}/srv/app.git");
        // (file:// names nothing another machine can reach, so it is refused.)
        let refused = start_worktree(
            &runner,
            &StartHostWorktree { origin: Some(origin), name: "one".into(), ..Default::default() },
        );
        assert!(refused.unwrap_err().contains("could clone from"));
        let none = start_worktree(
            &runner,
            &StartHostWorktree { name: "one".into(), ..Default::default() },
        );
        assert!(none.unwrap_err().contains("no remote"));

        // Known repository: no clone, the prepare script runs in the worktree.
        let repo = clone_dest(&home, "app");
        ensure_clone(&runner, &format!("{home}/srv/app.git"), &repo).unwrap();
        let started = start_worktree(
            &runner,
            &StartHostWorktree {
                repo: Some(repo.clone()),
                name: "one".into(),
                prepare_script: Some("echo ready > ready.txt".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(started.cloned, None);
        assert_eq!(started.repo, repo);
        assert_eq!(started.prepare_error, None);
        assert!(Path::new(&started.created.path).join("ready.txt").exists());
        assert_eq!(started.listed.worktrees.len(), 2);
        assert_eq!(started.list_error, None);

        // A failing script leaves the worktree and says what happened.
        let failed = start_worktree(
            &runner,
            &StartHostWorktree {
                repo: Some(repo.clone()),
                name: "two".into(),
                prepare_script: Some("exit 9".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(failed.prepare_error.unwrap().contains("exit 9"));
        assert!(Path::new(&failed.created.path).exists());

        // A worktree is not a repository to make worktrees of.
        let inside = start_worktree(
            &runner,
            &StartHostWorktree {
                repo: Some(started.created.path.clone()),
                name: "three".into(),
                ..Default::default()
            },
        );
        assert!(inside.unwrap_err().contains("main checkout"));
    }

    #[test]
    fn a_home_behind_a_link_gives_the_paths_git_reports() {
        let (dir, runner, _remote) = fixture();
        let real = home_dir(&runner).unwrap();
        sh(&runner, &real, "mkdir -p srv && mv remote.git srv/app.git && ln -s . linked");
        // The account's home is a link to where it really is.
        let linked = Scratch { home: format!("{real}/linked") };
        sh(
            &linked,
            &real,
            &format!(
                "git config --file {real}/gitconfig url.{real}/srv/app.git.insteadOf https://example.com/team/app.git"
            ),
        );
        let runner = WithConfig(linked, format!("{real}/gitconfig"));
        let started = start_worktree(
            &runner,
            &StartHostWorktree {
                origin: Some("https://example.com/team/app.git".into()),
                name: "one".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(started.cloned, Some(Cloned::New));
        assert_eq!(started.repo, format!("{real}/tempest/repos/app"));
        assert_eq!(started.created.path, format!("{real}/tempest/worktrees/repos-app/one"));
        assert_eq!(started.origin.as_deref(), Some("https://example.com/team/app.git"));
        assert!(started.listed.worktrees.iter().any(|listed| listed.path == started.created.path));
        // Asked again, the clone is found rather than made.
        let again = start_worktree(
            &runner,
            &StartHostWorktree {
                origin: Some("git@example.com:team/app.git".into()),
                name: "two".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(again.cloned, Some(Cloned::Found));
        drop(dir);
    }

    /// Has `1` done on the machine once a program was run with the argument `0`.
    struct Meanwhile<'a>(&'a str, &'a dyn Fn(), &'a Scratch);

    impl HostRunner for Meanwhile<'_> {
        fn run(
            &self,
            argv: &[&str],
            cwd: Option<&str>,
            within: Duration,
        ) -> Result<RunOutput, String> {
            let out = self.2.run(argv, cwd, within);
            if argv.contains(&self.0) {
                (self.1)();
            }
            out
        }
    }

    #[test]
    fn no_worktree_is_made_in_a_repository_put_in_the_place_of_the_one_accepted() {
        let (_dir, runner, remote) = fixture();
        let home = home_dir(&runner).unwrap();
        for project in ["app", "website"] {
            let address = format!("git@example.test:team/{project}.git");
            sh(
                &runner,
                &home,
                &format!(
                    "git clone -q {remote} {project} && cd {project} \
                     && git config url.{remote}.insteadOf {address} \
                     && git remote set-url origin {address}"
                ),
            );
        }
        let current = format!("{home}/current");
        let lead_to = |project: &str| {
            sh(&runner, &home, &format!("rm -f current && ln -s {project} current"));
        };
        let nothing_made = || {
            for project in ["app", "website"] {
                let listed = list_worktrees(&runner, &format!("{home}/{project}")).unwrap();
                assert_eq!(listed.worktrees.len(), 1, "{project}");
                assert_eq!(
                    ref_exists(&runner, &format!("{home}/{project}"), "refs/heads/task"),
                    Ok(false)
                );
            }
        };
        let start = |accepted: Option<RepoProbe>| StartHostWorktree {
            repo: Some(current.clone()),
            accepted,
            name: "task".into(),
            ..Default::default()
        };

        // 1. Between the look that accepted it and making the worktree.
        lead_to("app");
        let clone = HostRepo {
            machine: "box".into(),
            path: current.clone(),
            name: "current".into(),
            local_repo: None,
            origin: RemoteId::of("git@example.test:team/app.git"),
            managed: false,
        };
        let accepted = probe_same_clone(&runner, &clone, None).unwrap();
        lead_to("website");
        let error = start_worktree(&runner, &start(Some(accepted.clone()))).unwrap_err();
        assert!(error.starts_with(&format!("{current} was replaced")), "{error}");
        nothing_made();
        let error = probe_same_clone(&runner, &clone, None).unwrap_err();
        assert!(error.contains("another remote than it had"), "{error}");

        // 2. While the remote is fetched, whether it was accepted before or not.
        for accepted in [Some(accepted.clone()), None] {
            lead_to("app");
            let switch = || lead_to("website");
            let runner = Meanwhile("fetch", &switch, &runner);
            let error = start_worktree(&runner, &start(accepted)).unwrap_err();
            assert!(error.starts_with(&format!("{current} was replaced")), "{error}");
            nothing_made();
        }

        // 3. The same folder, with another remote.
        lead_to("app");
        let set_remote = |project: &str| {
            let address = format!("git@example.test:team/{project}.git");
            sh(&runner, &current, &format!("git remote set-url origin {address}"));
        };
        set_remote("website");
        assert!(start_worktree(&runner, &start(Some(accepted.clone()))).is_err());
        nothing_made();

        // 4. Nothing changed.
        set_remote("app");
        let started = start_worktree(&runner, &start(Some(accepted))).unwrap();
        assert_eq!(started.repo, current);
        assert_eq!(started.origin.as_deref(), Some("git@example.test:team/app.git"));
    }

    /// The line to the machine is lost as soon as a worktree is made there.
    struct LostOnceMade(Scratch, std::cell::Cell<bool>);

    impl HostRunner for LostOnceMade {
        fn run(
            &self,
            argv: &[&str],
            cwd: Option<&str>,
            within: Duration,
        ) -> Result<RunOutput, String> {
            if self.1.get() {
                return Err("connection lost".to_owned());
            }
            let out = self.0.run(argv, cwd, within);
            self.1.set(argv.windows(2).any(|two| two == ["worktree", "add"]));
            out
        }
    }

    #[test]
    fn a_worktree_is_kept_though_the_machine_is_lost_once_it_is_made() {
        let (_dir, runner, remote) = fixture();
        let real = home_dir(&runner).unwrap();
        let repo = clone_dest(&real, "app");
        ensure_clone(&runner, &remote, &repo).unwrap();
        // It cannot be asked any more what git calls a folder behind a link.
        sh(&runner, &real, "ln -s . linked");
        let lost = LostOnceMade(Scratch { home: format!("{real}/linked") }, false.into());
        let before = Instant::now();
        let started = start_worktree(
            &lost,
            &StartHostWorktree {
                repo: Some(repo.clone()),
                name: "one".into(),
                branch: Some("me/one".into()),
                prepare_script: Some("true".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(started.list_error.as_deref(), Some("connection lost"));
        let unprepared = started.prepare_error.unwrap();
        assert!(unprepared.contains("could not be run: connection lost"), "{unprepared}");
        // Nobody could look which branch the prepare script left it on.
        let mut new = ListedHostWorktree { path: started.created.path.clone(), branch: None };
        assert_eq!(started.listed.worktrees, std::slice::from_ref(&new));
        // An answer from before it was made does not count against it.
        assert!(started.listed.answered > before);

        let listed = list_worktrees(&runner, &repo).unwrap().worktrees;
        assert_eq!(listed.len(), 2);
        new.branch = Some("me/one".to_owned());
        assert!(listed.contains(&new), "git calls it the same: {listed:?}");
    }

    #[test]
    fn a_clone_whose_path_goes_through_a_link_is_a_main_checkout() {
        let (_dir, runner, remote) = fixture();
        let home = home_dir(&runner).unwrap();
        sh(&runner, &home, "mkdir srv data");
        let (saved, moved) = (format!("{home}/srv/app"), format!("{home}/data/app"));
        ensure_clone(&runner, &remote, &saved).unwrap();
        // It is moved after it was saved, and a link is left in its place.
        sh(&runner, &home, "mv srv/app data/app && ln -s ../data/app srv/app");
        assert_eq!(probe_main_checkout(&runner, &saved).map(|probe| probe.main), Ok(moved.clone()));
        assert!(probe_main_checkout(&runner, &moved).is_ok());
        let started = start_worktree(
            &runner,
            &StartHostWorktree {
                repo: Some(saved.clone()),
                name: "one".into(),
                ..Default::default()
            },
        )
        .unwrap();
        // It is still known by the path it was saved under.
        assert_eq!(started.repo, saved);
        assert_eq!(started.listed.worktrees[0].path, moved);
        // The listing says that this is the main checkout by git's path, and
        // still does when the machine cannot say where the link leads.
        let main = |kept: &str, leads_elsewhere| {
            Some(MovedMain { kept: kept.to_owned(), path: moved.clone(), leads_elsewhere })
        };
        assert_eq!(started.listed.moved, main(&saved, false));
        assert_eq!(list_worktrees(&runner, &saved).unwrap().moved, main(&saved, false));
        let unsure = Slow(&runner, PHYSICAL_SCRIPT, false);
        assert_eq!(list_worktrees(&unsure, &saved).unwrap().moved, main(&saved, false));
        assert_eq!(list_worktrees(&runner, &moved).unwrap().moved, None);
        // By git's path, it is still not removed as a worktree of the clone.
        let refused =
            remove_worktree(&runner, &saved, &moved, HostRemoval::Unforced, None).unwrap_err();
        assert!(refused.contains("main checkout is not removed"), "{refused}");

        // A link to a worktree, or into the checkout, is not one to it.
        sh(
            &runner,
            &home,
            &format!(
                "mkdir -p data/app/sub/deeper && ln -s {} task && ln -s data/app/sub sub \
                 && ln -s sub/deeper data/app/link",
                started.created.path
            ),
        );
        for other in ["task", "sub", "data/app/link/.."] {
            let other = format!("{home}/{other}");
            let refused = format!("{other} is not a Git repository's main checkout");
            assert_eq!(probe_main_checkout(&runner, &other), Err(refused));
        }
        // Kept under a link to a worktree, it is not that one that is spared.
        let task = format!("{home}/task");
        assert_eq!(list_worktrees(&runner, &task).unwrap().moved, main(&task, true));
        // Nor is a folder in the checkout the checkout.
        let sub = format!("{home}/sub");
        assert_eq!(list_worktrees(&runner, &sub).unwrap().moved, main(&sub, true));
        let refused =
            remove_worktree(&runner, &task, &moved, HostRemoval::Unforced, None).unwrap_err();
        assert!(refused.contains("main checkout is not removed"), "{refused}");
        assert_eq!(
            remove_worktree(&runner, &task, &started.created.path, HostRemoval::Unforced, None),
            Ok(None)
        );
        // Also one whose name goes on in another line.
        let broken = format!("{moved}\nblue");
        std::fs::rename(&moved, &broken).unwrap();
        std::fs::remove_file(&saved).unwrap();
        std::os::unix::fs::symlink(&broken, &saved).unwrap();
        let listed = list_worktrees(&runner, &saved).unwrap();
        assert_eq!(listed.moved_main(&saved), Some(broken.as_str()));
        assert_eq!(listed.kept_path(&saved, &broken), saved);
        std::fs::rename(&broken, &moved).unwrap();
        std::fs::remove_file(&saved).unwrap();
        std::os::unix::fs::symlink(&moved, &saved).unwrap();

        // Not being told where it leads is not the same as it being another.
        let error =
            probe_main_checkout(&Slow(&runner, PHYSICAL_SCRIPT, false), &saved).unwrap_err();
        assert!(error.contains("too long"), "{error}");
        // What is said instead shows no sign-in, as with what git says.
        struct Refuses<'a>(&'a Scratch, RunOutput);
        impl HostRunner for Refuses<'_> {
            fn run(
                &self,
                argv: &[&str],
                cwd: Option<&str>,
                within: Duration,
            ) -> Result<RunOutput, String> {
                if !argv.contains(&PHYSICAL_SCRIPT) {
                    return self.0.run(argv, cwd, within);
                }
                Ok(self.1.clone())
            }
        }
        let said = |code, stderr: &str, truncated| {
            let out = RunOutput { code, stderr: stderr.into(), truncated, ..Default::default() };
            Refuses(&runner, out)
        };
        let whole = said(Some(1), "no mount: https://me:s3cret@example.test/team/app", false);
        let error = probe_main_checkout(&whole, &saved).unwrap_err();
        assert!(error.starts_with("no mount: ") && !error.contains("s3cret"), "{error}");
        let cut = said(Some(1), "no mount: https://me:s3cret", true);
        let error = probe_main_checkout(&cut, &saved).unwrap_err();
        assert!(error.contains("cut off") && !error.contains("s3cret"), "{error}");
        let error = physical(&said(None, "", false), "/mnt/https://me:s3cret@example.test/app");
        let error = error.unwrap_err();
        assert!(error.contains("too long") && !error.contains("s3cret"), "{error}");
        let error = physical(
            &said(None, "", false),
            "/srv/ssh:/box/https://alice:pw@example.test/app?token=t0k3n",
        )
        .unwrap_err();
        assert!(
            error.contains("too long")
                && !error.contains("alice")
                && !error.contains("pw")
                && !error.contains("t0k3n"),
            "{error}"
        );
        // Escape sequences splitting the scheme, and scheme-less sign-in folder names.
        for path in [
            "/srv/http\x1b[0ms:/alice:pw@box/app?token=sample",
            "/srv/http\x1b[0ms:/box/app?sample",
            "/srv/me:s3cret@git.example/current",
            "/srv/https:/alice:s3cret@example.test/app",
            "/srv/https://example.test/app?token=t0k3n",
        ] {
            let timeout = physical(&said(None, "", false), path).unwrap_err();
            let unsure = not_told(path);
            for secret in ["alice", "pw", "s3cret", "t0k3n", "sample"] {
                assert!(!timeout.contains(secret), "{path:?} -> {timeout:?}");
                assert!(!unsure.contains(secret), "{path:?} -> {unsure:?}");
            }
        }
        assert_eq!(not_told("/srv/app"), "The host did not say in time whose worktree /srv/app is");
    }

    #[test]
    fn a_clone_is_recognised_whatever_its_folder_is_called() {
        let (_dir, runner, remote) = fixture();
        let home = home_dir(&runner).unwrap();
        let origin = "https://example.test/team/app.git";
        let config = format!("{home}/gitconfig");
        std::fs::write(&config, format!("[url \"{remote}\"]\n\tinsteadOf = {origin}\n")).unwrap();
        let runner = WithConfig(runner, config);
        std::fs::create_dir_all(format!("{home}/tempest/repos")).unwrap();
        let link = clone_dest(&home, "app");
        for name in ["app\r", "app\nold", "app\n", "app\n\nworktree "] {
            // Where Tempest clones to is a link to it.
            let clone = format!("{home}/data/{name}");
            ensure_clone(&runner, origin, &clone).unwrap();
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&clone, &link).unwrap();

            let start = StartHostWorktree {
                origin: Some(origin.into()),
                name: "one".into(),
                ..Default::default()
            };
            let started = start_worktree(&runner, &start).unwrap();
            assert_eq!((&started.repo, started.cloned), (&clone, Some(Cloned::Found)));
            let made = started.created.path;
            assert_eq!(made, format!("{home}/tempest/worktrees/data-{name}/one"));
            // Git's answers name the same folders.
            let listed: Vec<_> = started.listed.worktrees.iter().map(|one| &one.path).collect();
            assert_eq!(listed, [&clone, &made]);
            assert_eq!(started.listed.moved, None);
            for folder in [&clone, &made] {
                let probe = probe_repo(&runner, folder).unwrap().unwrap();
                assert_eq!((&probe.main, &probe.toplevel), (&clone, folder));
            }
        }
    }

    #[test]
    fn a_worktree_is_listed_whatever_its_folder_is_called() {
        let (_dir, runner, remote) = fixture();
        let home = home_dir(&runner).unwrap();
        let repo = format!("{home}/app");
        ensure_clone(&runner, &remote, &repo).unwrap();
        let mut made = vec![(repo.clone(), Some("main".to_owned()))];
        // Git says `bare` and `prunable` itself, of one that is not listed.
        for name in ["wt\nbare", "wt\nprunable x", "wt\nold", "wt\n", "wt\n\nworktree ", "wt\r"] {
            let (path, branch) = (format!("{home}/{name}"), format!("b{}", made.len()));
            let add = ["git", "worktree", "add", "-q", "-b", &branch, "--", &path];
            assert!(runner.run(&add, Some(&repo), QUICK).unwrap().succeeded(), "{name:?}");
            made.push((path, Some(branch)));
        }
        let listed = || {
            let listed = list_worktrees(&runner, &repo).unwrap().worktrees;
            let mut listed: Vec<_> = listed.into_iter().map(|w| (w.path, w.branch)).collect();
            listed.sort();
            listed
        };
        made.sort();
        assert_eq!(listed(), made);
        // By that path it is removed, and the others stay.
        let gone = format!("{home}/wt\nbare");
        assert_eq!(remove_worktree(&runner, &repo, &gone, HostRemoval::Unforced, None), Ok(None));
        made.retain(|(path, _)| *path != gone);
        assert_eq!(listed(), made);
    }

    #[test]
    fn a_repository_is_recognised_by_a_git_that_gives_no_full_paths() {
        let (_dir, runner, remote) = fixture();
        let home = runner.home.clone();
        let old = OldGit::new(&runner, &home);
        for (number, name) in ["app", "app\nold", "app\n"].into_iter().enumerate() {
            let main = format!("{home}/{number}/{name}");
            ensure_clone(&old, &remote, &main).unwrap();
            let origin = "git@example.test:team/app.git";
            let known_as = format!(
                "git remote set-url origin {origin} && git config url.{remote}.insteadOf {origin}"
            );
            sh(&runner, &main, &known_as);
            assert_eq!(ensure_clone(&old, origin, &main), Ok(Cloned::Found), "{name:?}");
            sh(
                &runner,
                &main,
                "git worktree add -q -b \"side$(git branch | wc -l | tr -d ' ')\" '../side\n' \
                 && mkdir -p sub/two '../side\n/sub' && ln -s \"$PWD/sub\" ../link",
            );
            let ask = ["git", "rev-parse", FULL_PATHS, "--git-common-dir"];
            let said = old.run(&ask, Some(&main), QUICK).unwrap().stdout;
            assert_eq!(said, format!("{FULL_PATHS}\n.git\n"));
            let side = format!("{home}/{number}/side\n");
            for (folder, toplevel) in [
                (main.clone(), &main),
                (format!("{main}/sub/two"), &main),
                (format!("{home}/{number}/link"), &main),
                (format!("{home}/{number}/link/two"), &main),
                (side.clone(), &side),
                (format!("{side}/sub"), &side),
            ] {
                let probe = probe_repo(&old, &folder).unwrap().expect(&folder);
                assert_eq!((&probe.main, &probe.toplevel), (&main, toplevel), "{folder:?}");
                assert_eq!(Ok(Some(probe)), probe_repo(&runner, &folder), "{folder:?}");
            }
        }

        // What is not one is still a plain folder.
        let submodule = format!(
            "git init -q super && git -C super -c protocol.file.allow=always submodule --quiet add {remote} part"
        );
        sh(&runner, &home, &submodule);
        for folder in [&home, &remote, &format!("{home}/0/app/.git"), &format!("{home}/super/part")]
        {
            assert_eq!(probe_repo(&runner, folder), Ok(None), "{folder}");
            assert_eq!(probe_repo(&old, folder), Ok(None), "{folder}");
        }

        // A worktree is made there, and found.
        let repo = format!("{home}/0/app");
        let start = StartHostWorktree {
            repo: Some(repo.clone()),
            name: "one".into(),
            ..Default::default()
        };
        let started = start_worktree(&old, &start).unwrap();
        assert_eq!((&started.repo, &started.listed.moved), (&repo, &None));
        assert_eq!(started.created.warnings, [""; 0]);
        assert!(lists(&started.listed, &started.created.path));

        // One git before 2.5 has no worktrees, and prints back what it is asked
        // for as well.
        let older = OldGit::without_worktrees(&runner, &home);
        let error = probe_main_checkout(&older, &repo).unwrap_err();
        assert!(error.contains("Git is too old"), "{error}");
    }

    #[test]
    fn a_copied_worktree_is_told_by_a_git_that_gives_no_full_paths() {
        let (_dir, runner, remote) = fixture();
        let home = runner.home.clone();
        let old = OldGit::new(&runner, &home);
        sh(
            &runner,
            &home,
            &format!(
                "git clone -q {remote} a && git clone -q {remote} b \
                 && git -C b worktree add -q -b task ../task \
                 && git -C b worktree add -q -b side ../side"
            ),
        );
        let (a, b, side) = (format!("{home}/a"), format!("{home}/b"), format!("{home}/side"));
        let others = || {
            let again = list_again(&old, &a, std::slice::from_ref(&side), &[]).unwrap();
            assert!(again.plain.is_empty() && again.unsure.is_empty(), "{again:?}");
            again.others.into_iter().map(|(there, _)| there.main).collect::<Vec<_>>()
        };
        assert_eq!(others(), [b]);
        // Git still lists the locked one that was there.
        sh(&runner, &home, "git -C b worktree lock ../side && rm -rf side && cp -R task side");
        assert_eq!(others(), [""; 0]);
    }

    #[test]
    fn worktrees_are_listed_by_a_git_that_cannot_end_lines_in_nul() {
        let (_dir, runner, remote) = fixture();
        let home = home_dir(&runner).unwrap();
        let repo = format!("{home}/app");
        ensure_clone(&runner, &remote, &repo).unwrap();
        let old = OldGit::new(&runner, &home);
        sh(&runner, &repo, "git worktree add -q -b fix ../fix && git worktree add -q -d ../loose");
        let listed = list_worktrees(&old, &repo).unwrap();
        assert_eq!(listed.worktrees.len(), 3, "{listed:?}");
        assert_eq!(listed.worktrees, list_worktrees(&runner, &repo).unwrap().worktrees);
        assert_eq!(listed.moved, None);

        // What went wrong is said as by any other.
        let error = list_worktrees(&old, &home).unwrap_err();
        assert!(error.contains("not a git repository"), "{error}");

        // It names a folder only up to a line break, which is still known for
        // where a link leads.
        sh(&runner, &home, "mv app 'moved\nto' && ln -s 'moved\nto' app");
        let main = |path: &str| {
            let path = format!("{home}/{path}");
            Some(MovedMain { kept: repo.clone(), path, leads_elsewhere: false })
        };
        assert_eq!(list_worktrees(&old, &repo).unwrap().moved, main("moved"));
        assert_eq!(list_worktrees(&runner, &repo).unwrap().moved, main("moved\nto"));
    }

    #[test]
    fn worktree_timestamps_reads_creation_and_last_modified_including_nested_edits_and_renames() {
        let (dir, runner, _remote) = fixture();
        let home = runner.home.clone();
        let repo = format!("{home}/seed");
        let wt_a = format!("{home}/wt-a");
        let wt_b = format!("{home}/wt-b");
        assert!(
            runner
                .run(&["git", "worktree", "add", "-q", "-b", "a", &wt_a], Some(&repo), QUICK)
                .unwrap()
                .succeeded()
        );
        std::thread::sleep(Duration::from_millis(30));
        assert!(
            runner
                .run(&["git", "worktree", "add", "-q", "-b", "b", &wt_b], Some(&repo), QUICK)
                .unwrap()
                .succeeded()
        );

        let initial = worktree_timestamps(&runner, &[wt_a.as_str(), wt_b.as_str()]);
        assert_eq!(initial.len(), 2);
        let (_, c_a, m_a0) = &initial[0];
        let (_, c_b, m_b0) = &initial[1];
        assert!(m_a0.is_some() && m_b0.is_some());
        if let (Some(ca), Some(cb)) = (c_a, c_b) {
            assert!(cb >= ca, "newer worktree should have creation time >= older ({cb} >= {ca})");
        }

        // Editing an existing file inside an untracked directory in wt_a advances its mtime.
        std::fs::create_dir_all(format!("{wt_a}/drafts")).unwrap();
        std::fs::write(format!("{wt_a}/drafts/note.txt"), "v1\n").unwrap();
        let mid = worktree_timestamps(&runner, &[wt_a.as_str()])[0].2.unwrap();
        std::thread::sleep(Duration::from_millis(30));
        std::fs::write(format!("{wt_a}/drafts/note.txt"), "v2 edited\n").unwrap();
        let after_edit = worktree_timestamps(&runner, &[wt_a.as_str()])[0].2.unwrap();
        assert!(after_edit > mid, "untracked dir in-place edit should advance mtime");

        // Pure staged rename between nested directories also advances mtime.
        std::fs::remove_dir_all(format!("{wt_a}/drafts")).unwrap();
        std::fs::create_dir_all(format!("{wt_a}/src")).unwrap();
        std::fs::create_dir_all(format!("{wt_a}/docs")).unwrap();
        std::fs::write(format!("{wt_a}/src/old.txt"), "same\n").unwrap();
        std::fs::write(format!("{wt_a}/docs/keep.txt"), "keep\n").unwrap();
        assert!(
            runner
                .run(&["git", "add", "src/old.txt", "docs/keep.txt"], Some(&wt_a), QUICK)
                .unwrap()
                .succeeded()
        );
        assert!(
            runner
                .run(&["git", "commit", "-q", "-m", "nested"], Some(&wt_a), QUICK)
                .unwrap()
                .succeeded()
        );
        let before_mv = worktree_timestamps(&runner, &[wt_a.as_str()])[0].2.unwrap();
        std::thread::sleep(Duration::from_millis(30));
        assert!(
            runner
                .run(&["git", "mv", "src/old.txt", "docs/new.txt"], Some(&wt_a), QUICK)
                .unwrap()
                .succeeded()
        );
        let after_mv = worktree_timestamps(&runner, &[wt_a.as_str()])[0].2.unwrap();
        assert!(
            after_mv > before_mv,
            "staged rename should advance mtime ({after_mv} > {before_mv})"
        );

        drop(dir);
    }

    #[test]
    fn start_worktree_with_can_skip_listing_and_stop_before_adding() {
        let (_dir, runner, remote) = fixture();
        let home = home_dir(&runner).unwrap();
        let repo = format!("{home}/app");
        ensure_clone(&runner, &remote, &repo).unwrap();
        let start = StartHostWorktree {
            repo: Some(repo.clone()),
            name: "task-1".into(),
            branch: Some("me/task-1".into()),
            skip_list: true,
            ..Default::default()
        };

        // Returning an error from `before_add` prevents `git worktree add` from running.
        let mut seen_dest = None;
        let err = start_worktree_with(&runner, &start, |dest, _| {
            seen_dest = Some(dest.to_owned());
            Err("disk full".to_owned())
        })
        .unwrap_err();
        assert_eq!(err, "disk full");
        let dest = seen_dest.expect("before_add received resolved destination");
        assert!(!Path::new(&dest).exists(), "git worktree add must not run on error");

        // With `skip_list: true`, `before_add` runs right before adding and listing is skipped.
        let mut saw = None;
        let mut saw_commit = None;
        let started = start_worktree_with(&runner, &start, |path, commit| {
            assert!(!Path::new(path).exists(), "before_add runs before worktree exists");
            saw = Some(path.to_owned());
            saw_commit = commit.map(str::to_owned);
            Ok(())
        })
        .unwrap();
        assert_eq!(saw.as_deref(), Some(started.created.path.as_str()));
        assert_eq!(saw_commit, started.created.commit);
        assert_eq!(
            started.created.commit.as_deref(),
            branch_target(&runner, &repo, "me/task-1").unwrap().as_deref()
        );
        assert!(Path::new(&started.created.path).is_dir());
        assert_eq!(started.list_error, None);
        assert_eq!(started.listed.worktrees.len(), 1);
        assert_eq!(started.listed.worktrees[0].path, started.created.path);
        assert_eq!(started.listed.worktrees[0].branch, None, "skipped listing leaves branch unset");
    }

    #[test]
    fn current_branch_ignores_tag_with_same_name_and_handles_detached_head() {
        let (_dir, runner, remote) = fixture();
        let home = home_dir(&runner).unwrap();
        let repo = format!("{home}/app");
        ensure_clone(&runner, &remote, &repo).unwrap();
        let start = StartHostWorktree {
            repo: Some(repo.clone()),
            name: "tem-42".into(),
            branch: Some("tem-42".into()),
            skip_list: true,
            ..Default::default()
        };
        let started = start_worktree(&runner, &start).unwrap();
        let wt = started.created.path;

        // Create a tag with the exact same name as the branch. `symbolic-ref --short`
        // would return `heads/tem-42`, but `current_branch` must still return `tem-42`.
        assert!(runner.run(&["git", "tag", "tem-42"], Some(&wt), QUICK).unwrap().succeeded());
        assert_eq!(current_branch(&runner, &wt).unwrap(), Some("tem-42".to_owned()));

        // Detached HEAD returns None.
        assert!(
            runner
                .run(&["git", "checkout", "--quiet", "--detach", "HEAD"], Some(&wt), QUICK)
                .unwrap()
                .succeeded()
        );
        assert_eq!(current_branch(&runner, &wt).unwrap(), None);
    }

    #[test]
    fn marked_file_edits_on_host_are_counted_and_keep_worktree() {
        let (_dir, runner, remote) = fixture();
        let home = runner.home.clone();
        let repo = format!("{home}/app");
        let wt = format!("{home}/wt-marked");
        sh(&runner, &home, &format!("git clone -q {remote} app"));
        sh(
            &runner,
            &repo,
            "mkdir -p keep drop \
             && printf 'orig\\n' > keep/settings.ini \
             && printf 'crlf\\n' > keep/crlf.txt \
             && printf 'keep/crlf.txt text eol=crlf\\n' > .gitattributes \
             && printf 'dollar\\n' > 'keep/$(echo nope).txt' \
             && printf 'omitted\\n' > drop/omitted.txt \
             && git add . && git commit -q -m files \
             && git worktree add -q ../wt-marked",
        );

        // Sparse-checkout omitted files (`S`, absent on disk) do not count.
        sh(
            &runner,
            &wt,
            "git sparse-checkout init --cone && git sparse-checkout set keep \
             && rm keep/crlf.txt && git checkout -q -- keep/crlf.txt \
             && git update-index --assume-unchanged keep/settings.ini keep/crlf.txt 'keep/$(echo nope).txt'",
        );
        assert_eq!(uncommitted_count(&runner, &wt), Ok(0));

        // Editing an `--assume-unchanged` file with shell metacharacters is counted
        // and blocks both Unforced and WithCommits removal.
        sh(&runner, &wt, "printf 'edited\\n' > 'keep/$(echo nope).txt'");
        assert_eq!(uncommitted_count(&runner, &wt), Ok(1));
        for removal in [HostRemoval::Unforced, HostRemoval::WithCommits] {
            let err = remove_worktree(&runner, &repo, &wt, removal, None).unwrap_err();
            assert!(err.contains("uncommitted changes"), "{removal:?}: {err}");
        }
        assert!(Path::new(&wt).join("keep/$(echo nope).txt").exists());

        // Switching to `--skip-worktree` and editing counts too; restoring returns to 0.
        sh(
            &runner,
            &wt,
            "printf 'dollar\\n' > 'keep/$(echo nope).txt' \
             && git update-index --no-assume-unchanged keep/settings.ini \
             && git update-index --skip-worktree keep/settings.ini",
        );
        assert_eq!(uncommitted_count(&runner, &wt), Ok(0));
        sh(&runner, &wt, "printf 'skip edit\\n' > keep/settings.ini");
        assert_eq!(uncommitted_count(&runner, &wt), Ok(1));
        let err = remove_worktree(&runner, &repo, &wt, HostRemoval::Unforced, None).unwrap_err();
        assert!(err.contains("uncommitted changes"), "{err}");

        // Agreeing to discard changes removes the worktree.
        assert_eq!(remove_worktree(&runner, &repo, &wt, HostRemoval::WithChanges, None), Ok(None));
        assert!(!Path::new(&wt).exists());

        // Staged + marked + locally edited files with spaces or ` -> ` in rename sources
        // must each be counted once rather than double-counted.
        let wt_dedup = format!("{home}/wt-dedup");
        sh(
            &runner,
            &repo,
            &format!(
                "printf 's1\\n' > 'local settings.ini' \
                 && printf 'r1\\n' > 'old -> name' \
                 && git add . && git commit -q -m dedup \
                 && git worktree add -q {wt_dedup}"
            ),
        );
        sh(
            &runner,
            &wt_dedup,
            "printf 's2\\n' > 'local settings.ini' \
             && git add 'local settings.ini' \
             && git update-index --assume-unchanged 'local settings.ini' \
             && printf 's3\\n' > 'local settings.ini' \
             && git mv 'old -> name' 'new -> dest' \
             && git update-index --assume-unchanged 'new -> dest' \
             && printf 'r2\\n' > 'new -> dest'",
        );
        assert_eq!(uncommitted_count(&runner, &wt_dedup), Ok(2));

        // A marked-file edit inside a tracked submodule is reported by `submodule_work`.
        let wt_sub = format!("{home}/wt-sub-marked");
        sh(
            &runner,
            &repo,
            &format!(
                "git -c protocol.file.allow=always submodule -q add {remote} lib \
                 && git commit -q -m sub \
                 && git worktree add -q {wt_sub}"
            ),
        );
        sh(
            &runner,
            &wt_sub,
            "git -c protocol.file.allow=always submodule -q update --init \
             && git -C lib update-index --assume-unchanged a.txt",
        );
        assert_eq!(submodule_work(&runner, &wt_sub), Ok(SubmoduleWork::default()));
        sh(&runner, &format!("{wt_sub}/lib"), "printf 'sub edit\\n' > a.txt");
        assert_eq!(
            submodule_work(&runner, &wt_sub),
            Ok(SubmoduleWork { commits: false, uncommitted: true })
        );
        let err =
            remove_worktree(&runner, &repo, &wt_sub, HostRemoval::WithCommits, None).unwrap_err();
        assert!(err.contains("uncommitted changes"), "{err}");
        assert!(Path::new(&wt_sub).join("lib/a.txt").exists());
    }

    #[test]
    fn a_branch_is_deleted_only_where_it_was_seen() {
        let (_dir, runner, remote) = fixture();
        let home = home_dir(&runner).unwrap();
        let repo = format!("{home}/app");
        ensure_clone(&runner, &remote, &repo).unwrap();
        let old = OldGit::new(&runner, &home);

        // `branch_target` ignores a tag with the same name and preserves trailing U+00A0.
        sh(
            &runner,
            &repo,
            "git branch topic && git tag topic && git config branch.topic.remote origin",
        );
        let topic_at = branch_target(&runner, &repo, "topic").unwrap().unwrap();
        assert_eq!(branch_target(&old, &repo, "topic").unwrap().as_deref(), Some(&*topic_at));
        assert_eq!(branch_target(&runner, &repo, "missing").unwrap(), None);
        assert_eq!(branch_target(&runner, &repo, "-bad").unwrap(), None);
        let seen = BranchAt { name: "topic".into(), at: topic_at.clone() };

        // Checked out in another worktree: worktree removed, branch kept, and
        // query tokens in the other worktree's directory name are hidden.
        let elsewhere = format!("{home}/elsewhere?access_token=s3cret-value");
        let scratch_wt = format!("{home}/scratch-wt");
        sh(
            &runner,
            &repo,
            &format!(
                "git worktree add -q '{elsewhere}' topic && git worktree add -q -b scratch {scratch_wt}"
            ),
        );
        let error =
            remove_worktree(&runner, &repo, &scratch_wt, HostRemoval::Unforced, Some(&seen))
                .unwrap()
                .expect("branch checked out elsewhere is kept");
        assert!(error.contains("checked out at"), "{error}");
        assert!(!error.contains("s3cret-value"), "query secret leaked: {error}");
        assert_eq!(branch_target(&runner, &repo, "topic").unwrap().as_deref(), Some(&*topic_at));

        // Rebase or bisect in progress on that branch in another worktree: branch kept;
        // a rebase or bisect of a different branch does not block deleting an unrelated branch.
        for (start, stop) in [
            ("git bisect start -q && git checkout -q --detach", "git bisect reset 2>&1"),
            ("! git rebase -q --force-rebase --exec false HEAD~1 2>&1", "git rebase --abort"),
        ] {
            sh(&runner, &elsewhere, "git commit -q --allow-empty -m more");
            let at = branch_target(&runner, &repo, "topic").unwrap().unwrap();
            sh(&runner, &elsewhere, start);
            let wt = format!("{home}/tmp-wt");
            sh(&runner, &repo, &format!("git worktree add -q -d {wt}"));
            let error = remove_worktree(
                &old,
                &repo,
                &wt,
                HostRemoval::Unforced,
                Some(&BranchAt { name: "topic".into(), at }),
            )
            .unwrap()
            .expect("branch being rebased or bisected is kept");
            assert!(error.contains("rebase or bisect"), "{error}");

            // Unrelated branch can still be deleted while `elsewhere` is rebasing/bisecting `topic`.
            let unrelated_wt = format!("{home}/unrelated-wt");
            sh(&runner, &repo, &format!("git worktree add -q -b unrelated {unrelated_wt}"));
            let unrelated_at = branch_target(&runner, &repo, "unrelated").unwrap().unwrap();
            assert_eq!(
                remove_worktree(
                    &old,
                    &repo,
                    &unrelated_wt,
                    HostRemoval::Unforced,
                    Some(&BranchAt { name: "unrelated".into(), at: unrelated_at }),
                ),
                Ok(None)
            );
            assert_eq!(branch_target(&runner, &repo, "unrelated").unwrap(), None);
            sh(&runner, &elsewhere, stop);
        }

        // A new commit made after `seen` keeps the branch and its config.
        sh(&runner, &elsewhere, "git commit -q --allow-empty -m late");
        let late = branch_target(&runner, &repo, "topic").unwrap().unwrap();
        assert_ne!(late, topic_at);
        let error = remove_worktree(&old, &repo, &elsewhere, HostRemoval::Unforced, Some(&seen))
            .unwrap()
            .expect("moved branch is kept");
        assert_eq!(error, BRANCH_MOVED_ERROR);
        assert!(!Path::new(&elsewhere).exists());
        assert_eq!(branch_target(&runner, &repo, "topic").unwrap().as_deref(), Some(&*late));
        assert_eq!(
            git_ok(&runner, &repo, &["config", "--local", "branch.topic.remote"], QUICK)
                .unwrap()
                .trim(),
            "origin"
        );

        // Invalid commit values never delete the branch.
        for bad_at in ["", "not-hex", "0000000000000000000000000000000000000000", &late[..12]] {
            let wt = format!("{home}/bad-at-wt");
            sh(&runner, &repo, &format!("git worktree add -q -d {wt}"));
            let err = remove_worktree(
                &runner,
                &repo,
                &wt,
                HostRemoval::Unforced,
                Some(&BranchAt { name: "topic".into(), at: bad_at.into() }),
            )
            .unwrap()
            .expect("invalid commit refuses branch deletion");
            assert!(err.contains("not valid"), "{bad_at}: {err}");
            assert_eq!(branch_target(&runner, &repo, "topic").unwrap().as_deref(), Some(&*late));
        }

        // Matching commit deletes the branch and its config, leaving the tag intact.
        let on_topic = format!("{home}/on-topic");
        sh(&runner, &repo, &format!("git worktree add -q {on_topic} topic"));
        let current = BranchAt { name: "topic".into(), at: late };
        assert_eq!(
            remove_worktree(&old, &repo, &on_topic, HostRemoval::Unforced, Some(&current)),
            Ok(None)
        );
        assert_eq!(branch_target(&runner, &repo, "topic").unwrap(), None);
        assert!(
            git(&runner, &repo, &["config", "--local", "branch.topic.remote"], QUICK).unwrap().code
                != Some(0)
        );
        assert!(ref_exists(&runner, &repo, "refs/tags/topic").unwrap());

        // Missing branch (even when `topic/sub` IS checked out) reports git's error,
        // not `BRANCH_MOVED_ERROR` and not `"checked out at"`.
        let sub_wt = format!("{home}/sub-wt");
        let missing_wt = format!("{home}/missing-wt");
        sh(
            &runner,
            &repo,
            &format!(
                "git worktree add -q -b topic/sub {sub_wt} && git worktree add -q -d {missing_wt}"
            ),
        );
        let error =
            remove_worktree(&runner, &repo, &missing_wt, HostRemoval::Unforced, Some(&seen))
                .unwrap()
                .expect("missing branch reports error");
        assert_ne!(error, BRANCH_MOVED_ERROR);
        assert!(!error.contains("checked out at"), "{error}");

        // Trailing Unicode whitespace (U+00A0) is preserved without affecting `plain`.
        let nbsp_branch = "plain\u{00A0}";
        let nbsp_wt = format!("{home}/nbsp-wt");
        sh(
            &runner,
            &repo,
            &format!("git branch plain && git worktree add -q -b '{nbsp_branch}' {nbsp_wt}"),
        );
        let nbsp_at = branch_target(&runner, &repo, nbsp_branch).unwrap().unwrap();
        assert_eq!(
            remove_worktree(
                &runner,
                &repo,
                &nbsp_wt,
                HostRemoval::Unforced,
                Some(&BranchAt { name: nbsp_branch.into(), at: nbsp_at }),
            ),
            Ok(None)
        );
        assert!(branch_target(&runner, &repo, "plain").unwrap().is_some());
        assert_eq!(branch_target(&runner, &repo, nbsp_branch).unwrap(), None);
    }

    /// A host runner whose `git` wrapper runs a shell hook right before or after
    /// `git update-ref --no-deref -d`, for deterministic race tests.
    struct GitHook<'a> {
        runner: &'a dyn HostRunner,
        path: String,
    }

    impl<'a> GitHook<'a> {
        fn new(runner: &'a dyn HostRunner, home: &str, name: &str, body: &str) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let bin = format!("{home}/hook-{name}");
            std::fs::create_dir_all(&bin).unwrap();
            let script = format!("#!/bin/sh\nPATH=${{PATH#*:}}\n{body}\n");
            let git_bin = format!("{bin}/git");
            std::fs::write(&git_bin, script).unwrap();
            std::fs::set_permissions(&git_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            let path = format!("PATH={bin}:{}", std::env::var("PATH").unwrap());
            Self { runner, path }
        }
    }

    impl HostRunner for GitHook<'_> {
        fn run(
            &self,
            argv: &[&str],
            cwd: Option<&str>,
            within: Duration,
        ) -> Result<RunOutput, String> {
            let env = ["env", &self.path];
            self.runner.run(&[&env, argv].concat(), cwd, within)
        }
    }

    #[test]
    fn concurrent_checkout_or_rebase_during_branch_delete_restores_the_branch() {
        let (_dir, runner, remote) = fixture();
        let home = home_dir(&runner).unwrap();
        let repo = format!("{home}/app");
        ensure_clone(&runner, &remote, &repo).unwrap();

        let other = format!("{home}/other");
        sh(
            &runner,
            &repo,
            &format!(
                "git branch topic && git config --local branch.topic.remote origin \
                 && git worktree add -q -d {other}"
            ),
        );
        let at = branch_target(&runner, &repo, "topic").unwrap().unwrap();
        let seen = BranchAt { name: "topic".into(), at: at.clone() };

        // 1. Another worktree checks out `topic` right between the pre-check
        //    and `git update-ref --no-deref -d`: post-check restores `topic`
        //    to `at` and preserves its config.
        let wt1 = format!("{home}/wt1");
        sh(&runner, &repo, &format!("git worktree add -q -d {wt1}"));
        let checkout_hook = GitHook::new(
            &runner,
            &home,
            "checkout",
            &format!(
                "if [ \"$1 $2 $3\" = 'update-ref --no-deref -d' ] && [ \"$4\" = 'refs/heads/topic' ]; then\n\
                   git -C '{other}' checkout -q topic\n\
                 fi\n\
                 exec git \"$@\""
            ),
        );
        let err = remove_worktree(&checkout_hook, &repo, &wt1, HostRemoval::Unforced, Some(&seen))
            .unwrap()
            .expect("concurrent checkout keeps the branch");
        assert!(err.contains("checked out at"), "{err}");
        assert_eq!(branch_target(&runner, &repo, "topic").unwrap().as_deref(), Some(&*at));
        assert_eq!(current_branch(&runner, &other).unwrap().as_deref(), Some("topic"));
        assert_eq!(head_commit(&runner, &other).unwrap(), at);
        assert_eq!(
            git_ok(&runner, &repo, &["config", "--local", "branch.topic.remote"], QUICK)
                .unwrap()
                .trim(),
            "origin"
        );

        // 2. Another worktree checks out `topic` before `update-ref -d` AND
        //    makes a new commit before the post-check restores: the restore
        //    never overwrites the newer commit.
        sh(&runner, &other, "git checkout -q --detach HEAD");
        let wt2 = format!("{home}/wt2");
        sh(&runner, &repo, &format!("git worktree add -q -d {wt2}"));
        let commit_after_del_hook = GitHook::new(
            &runner,
            &home,
            "checkout-commit",
            &format!(
                "if [ \"$1 $2 $3\" = 'update-ref --no-deref -d' ] && [ \"$4\" = 'refs/heads/topic' ]; then\n\
                   git -C '{other}' checkout -q topic\n\
                   git \"$@\" || exit $?\n\
                   git -C '{other}' commit -q --allow-empty -m 'committed after delete'\n\
                   exit 0\n\
                 fi\n\
                 exec git \"$@\""
            ),
        );
        let err = remove_worktree(
            &commit_after_del_hook,
            &repo,
            &wt2,
            HostRemoval::Unforced,
            Some(&seen),
        )
        .unwrap()
        .expect("concurrent checkout + commit keeps the branch");
        assert!(err.contains("checked out at"), "{err}");
        let after_commit = branch_target(&runner, &repo, "topic").unwrap().unwrap();
        assert_ne!(after_commit, at, "restore must never clobber a newer commit");
        assert_eq!(head_commit(&runner, &other).unwrap(), after_commit);
        assert_eq!(
            git_ok(&runner, &repo, &["config", "--local", "branch.topic.remote"], QUICK)
                .unwrap()
                .trim(),
            "origin"
        );

        // 3. Another worktree starts a rebase of `topic` right before
        //    `update-ref -d`: post-check restores `topic` and reports rebase.
        sh(&runner, &other, "git checkout -q --detach HEAD");
        let at2 = branch_target(&runner, &repo, "topic").unwrap().unwrap();
        let seen2 = BranchAt { name: "topic".into(), at: at2.clone() };
        let other_gitdir =
            ask_for_path(&runner, &other, "--git-dir").unwrap().expect("worktree gitdir");
        let wt3 = format!("{home}/wt3");
        sh(&runner, &repo, &format!("git worktree add -q -d {wt3}"));
        let rebase_hook = GitHook::new(
            &runner,
            &home,
            "rebase",
            &format!(
                "if [ \"$1 $2 $3\" = 'update-ref --no-deref -d' ] && [ \"$4\" = 'refs/heads/topic' ]; then\n\
                   mkdir -p '{other_gitdir}/rebase-merge'\n\
                   printf 'refs/heads/topic\\n' > '{other_gitdir}/rebase-merge/head-name'\n\
                 fi\n\
                 exec git \"$@\""
            ),
        );
        let err = remove_worktree(&rebase_hook, &repo, &wt3, HostRemoval::Unforced, Some(&seen2))
            .unwrap()
            .expect("concurrent rebase keeps the branch");
        assert!(err.contains("rebase or bisect"), "{err}");
        assert_eq!(branch_target(&runner, &repo, "topic").unwrap().as_deref(), Some(&*at2));
        assert_eq!(
            git_ok(&runner, &repo, &["config", "--local", "branch.topic.remote"], QUICK)
                .unwrap()
                .trim(),
            "origin"
        );

        // 4. If restoring the ref after a concurrent checkout fails (e.g. a
        //    lock conflict leaves the ref absent), report that it was deleted
        //    and could not be restored instead of claiming it survived.
        std::fs::remove_dir_all(format!("{other_gitdir}/rebase-merge")).unwrap();
        let wt4 = format!("{home}/wt4");
        sh(&runner, &repo, &format!("git worktree add -q -d {wt4}"));
        let fail_restore_hook = GitHook::new(
            &runner,
            &home,
            "fail-restore",
            &format!(
                "if [ \"$1 $2 $3\" = 'update-ref --no-deref -d' ] && [ \"$4\" = 'refs/heads/topic' ]; then\n\
                   git -C '{other}' checkout -q topic\n\
                 elif [ \"$1 $2\" = 'update-ref --no-deref' ] && [ \"$3\" = 'refs/heads/topic' ] && [ \"$5\" = '' ]; then\n\
                   echo 'fatal: cannot lock ref' >&2\n\
                   exit 128\n\
                 fi\n\
                 exec git \"$@\""
            ),
        );
        let err =
            remove_worktree(&fail_restore_hook, &repo, &wt4, HostRemoval::Unforced, Some(&seen2))
                .unwrap()
                .expect("failed restore reports an error");
        assert!(err.contains("could not be restored"), "{err}");
        assert!(err.contains(&at2), "{err}");
        assert_eq!(branch_target(&runner, &repo, "topic").unwrap(), None);

        // 5. Even if stdout from a failed restore (exit 13) is not valid UTF-8,
        //    the recovery commit ID is still reported.
        struct LossyRestore<'a>(&'a dyn HostRunner);
        impl HostRunner for LossyRestore<'_> {
            fn run(
                &self,
                argv: &[&str],
                cwd: Option<&str>,
                within: Duration,
            ) -> Result<RunOutput, String> {
                if argv.get(2) == Some(&DELETE_BRANCH_SCRIPT) {
                    return Ok(RunOutput {
                        code: Some(13),
                        stdout: "/srv/bad-\u{FFFD}".to_owned(),
                        stderr: String::new(),
                        truncated: false,
                        stdout_lossy: true,
                    });
                }
                self.0.run(argv, cwd, within)
            }
        }
        let lossy_err = delete_branch(&LossyRestore(&runner), &repo, &seen2)
            .expect_err("lossy restore failure still returns recovery error");
        assert!(lossy_err.contains("could not be restored"), "{lossy_err}");
        assert!(lossy_err.contains(&at2), "{lossy_err}");
        assert!(!lossy_err.contains('\u{FFFD}'), "{lossy_err}");

        // 6. An in-flight checkout holding `index.lock` while `update-ref -d`
        //    runs, and only attaching HEAD after `index.lock` clears, is waited
        //    out, detected, and restored without losing the branch.
        sh(&runner, &repo, &format!("git update-ref refs/heads/topic {at2}"));
        sh(&runner, &other, "git checkout -q --detach HEAD");
        let wt5 = format!("{home}/wt5");
        sh(&runner, &repo, &format!("git worktree add -q -d {wt5}"));
        let inflight_hook = GitHook::new(
            &runner,
            &home,
            "inflight-checkout",
            &format!(
                "if [ \"$1 $2 $3\" = 'update-ref --no-deref -d' ] && [ \"$4\" = 'refs/heads/topic' ]; then\n\
                   : > '{other_gitdir}/index.lock'\n\
                   (sleep 0.2; rm -f '{other_gitdir}/index.lock'; git --git-dir='{other_gitdir}' symbolic-ref HEAD refs/heads/topic) </dev/null >/dev/null 2>&1 &\n\
                 fi\n\
                 exec git \"$@\""
            ),
        );
        let err = remove_worktree(&inflight_hook, &repo, &wt5, HostRemoval::Unforced, Some(&seen2))
            .unwrap()
            .expect("in-flight checkout keeps and restores the branch");
        assert!(err.contains("checked out at"), "{err}");
        assert_eq!(branch_target(&runner, &repo, "topic").unwrap().as_deref(), Some(&*at2));
        assert_eq!(current_branch(&runner, &other).unwrap().as_deref(), Some("topic"));
        assert_eq!(
            git_ok(&runner, &repo, &["config", "--local", "branch.topic.remote"], QUICK)
                .unwrap()
                .trim(),
            "origin"
        );

        // 7. A persistent `index.lock` in another worktree fails closed before
        //    deleting the ref.
        sh(&runner, &other, "git checkout -q --detach HEAD");
        let wt6 = format!("{home}/wt6");
        sh(&runner, &repo, &format!("git worktree add -q -d {wt6}"));
        std::fs::write(format!("{other_gitdir}/index.lock"), b"").unwrap();
        let err = remove_worktree(&runner, &repo, &wt6, HostRemoval::Unforced, Some(&seen2))
            .unwrap()
            .expect("persistent index.lock refuses branch deletion");
        std::fs::remove_file(format!("{other_gitdir}/index.lock")).unwrap();
        assert!(err.contains("in progress"), "{err}");
        assert_eq!(branch_target(&runner, &repo, "topic").unwrap().as_deref(), Some(&*at2));
    }

    #[test]
    fn recreating_a_branch_before_config_cleanup_preserves_its_settings() {
        let (_dir, runner, remote) = fixture();
        let home = home_dir(&runner).unwrap();
        let repo = format!("{home}/app");
        ensure_clone(&runner, &remote, &repo).unwrap();

        // 1. Deleted branch had NO local config, and another process recreates
        //    it with tracking settings right after `update-ref -d`.
        let wt1 = format!("{home}/recreate-nocfg");
        sh(&runner, &repo, &format!("git worktree add -q --no-track -b fresh {wt1} HEAD"));
        let fresh_at = branch_target(&runner, &repo, "fresh").unwrap().unwrap();
        let hook1 = GitHook::new(
            &runner,
            &home,
            "recreate-nocfg",
            "if [ \"$1 $2 $3\" = 'update-ref --no-deref -d' ] && [ \"$4\" = 'refs/heads/fresh' ]; then\n\
               git \"$@\" || exit $?\n\
               git branch fresh HEAD\n\
               git config --local branch.fresh.remote upstream\n\
               git config --local branch.fresh.merge refs/heads/fresh\n\
               exit 0\n\
             fi\n\
             exec git \"$@\"",
        );
        assert_eq!(
            remove_worktree(
                &hook1,
                &repo,
                &wt1,
                HostRemoval::Unforced,
                Some(&BranchAt { name: "fresh".into(), at: fresh_at }),
            ),
            Ok(None)
        );
        assert_eq!(
            git_ok(&runner, &repo, &["config", "--local", "branch.fresh.remote"], QUICK)
                .unwrap()
                .trim(),
            "upstream"
        );
        assert_eq!(
            git_ok(&runner, &repo, &["config", "--local", "branch.fresh.merge"], QUICK)
                .unwrap()
                .trim(),
            "refs/heads/fresh"
        );

        // 2. Deleted branch DID have local config, and another process recreates
        //    it right after `update-ref -d` (even with the same `remote` value).
        let wt2 = format!("{home}/recreate-withcfg");
        sh(
            &runner,
            &repo,
            &format!(
                "git worktree add -q -b tracked {wt2} HEAD \
                 && git config --local branch.tracked.remote origin"
            ),
        );
        let tracked_at = branch_target(&runner, &repo, "tracked").unwrap().unwrap();
        let hook2 = GitHook::new(
            &runner,
            &home,
            "recreate-withcfg",
            "if [ \"$1 $2 $3\" = 'update-ref --no-deref -d' ] && [ \"$4\" = 'refs/heads/tracked' ]; then\n\
               git \"$@\" || exit $?\n\
               git branch tracked HEAD\n\
               git config --local branch.tracked.remote origin\n\
               git config --local branch.tracked.merge refs/heads/tracked\n\
               exit 0\n\
             fi\n\
             exec git \"$@\"",
        );
        assert_eq!(
            remove_worktree(
                &hook2,
                &repo,
                &wt2,
                HostRemoval::Unforced,
                Some(&BranchAt { name: "tracked".into(), at: tracked_at }),
            ),
            Ok(None)
        );
        assert_eq!(
            git_ok(&runner, &repo, &["config", "--local", "branch.tracked.remote"], QUICK)
                .unwrap()
                .trim(),
            "origin"
        );
        assert_eq!(
            git_ok(&runner, &repo, &["config", "--local", "branch.tracked.merge"], QUICK)
                .unwrap()
                .trim(),
            "refs/heads/tracked"
        );

        // 3. Regex metacharacters in branch name clean up only that exact
        //    branch's config section and leave sibling sub-branches untouched.
        let special = "feat/1.0+fix(a)";
        let sibling = "feat/1.0+fix(a).sub";
        let wt3 = format!("{home}/special-wt");
        sh(
            &runner,
            &repo,
            &format!(
                "git worktree add -q -b '{special}' {wt3} HEAD \
                 && git branch '{sibling}' \
                 && git config --local 'branch.{special}.remote' origin \
                 && git config --local 'branch.{sibling}.remote' upstream"
            ),
        );
        let special_at = branch_target(&runner, &repo, special).unwrap().unwrap();
        assert_eq!(
            remove_worktree(
                &runner,
                &repo,
                &wt3,
                HostRemoval::Unforced,
                Some(&BranchAt { name: special.into(), at: special_at }),
            ),
            Ok(None)
        );
        assert!(
            git(&runner, &repo, &["config", "--local", &format!("branch.{special}.remote")], QUICK)
                .unwrap()
                .code
                != Some(0)
        );
        assert_eq!(
            git_ok(
                &runner,
                &repo,
                &["config", "--local", &format!("branch.{sibling}.remote")],
                QUICK
            )
            .unwrap()
            .trim(),
            "upstream"
        );

        // 4. A multiline config value cannot collide with a separate entry added
        //    before config cleanup (`--null` preserves NUL record boundaries).
        let wt4 = format!("{home}/multiline-wt");
        sh(
            &runner,
            &repo,
            &format!(
                "git worktree add -q -b multi {wt4} HEAD \
                 && git config --local branch.multi.description \"$(printf 'first\\nbranch.multi.remote origin')\""
            ),
        );
        let multi_at = branch_target(&runner, &repo, "multi").unwrap().unwrap();
        let hook4 = GitHook::new(
            &runner,
            &home,
            "multiline-cfg",
            "if [ \"$1 $2 $3\" = 'update-ref --no-deref -d' ] && [ \"$4\" = 'refs/heads/multi' ]; then\n\
               git \"$@\" || exit $?\n\
               git config --local branch.multi.description first\n\
               git config --local branch.multi.remote origin\n\
               exit 0\n\
             fi\n\
             exec git \"$@\"",
        );
        assert_eq!(
            remove_worktree(
                &hook4,
                &repo,
                &wt4,
                HostRemoval::Unforced,
                Some(&BranchAt { name: "multi".into(), at: multi_at }),
            ),
            Ok(None)
        );
        assert_eq!(
            git_ok(&runner, &repo, &["config", "--local", "branch.multi.remote"], QUICK)
                .unwrap()
                .trim(),
            "origin"
        );

        // 5. Repeated 16-byte blocks in a config value (e.g. 128 vs 144 'A's)
        //    must not collapse in `od` and hide a settings edit.
        let wt5 = format!("{home}/repeat-wt");
        let a128 = "A".repeat(128);
        let a144 = "A".repeat(144);
        sh(
            &runner,
            &repo,
            &format!(
                "git worktree add -q -b repeat {wt5} HEAD \
                 && git config --local branch.repeat.description '{a128}'"
            ),
        );
        let repeat_at = branch_target(&runner, &repo, "repeat").unwrap().unwrap();
        let hook5 = GitHook::new(
            &runner,
            &home,
            "repeat-cfg",
            &format!(
                "if [ \"$1 $2 $3\" = 'update-ref --no-deref -d' ] && [ \"$4\" = 'refs/heads/repeat' ]; then\n\
                   git \"$@\" || exit $?\n\
                   git config --local branch.repeat.description '{a144}'\n\
                   exit 0\n\
                 fi\n\
                 exec git \"$@\""
            ),
        );
        assert_eq!(
            remove_worktree(
                &hook5,
                &repo,
                &wt5,
                HostRemoval::Unforced,
                Some(&BranchAt { name: "repeat".into(), at: repeat_at }),
            ),
            Ok(None)
        );
        assert_eq!(
            git_ok(&runner, &repo, &["config", "--local", "branch.repeat.description"], QUICK)
                .unwrap()
                .trim(),
            a144
        );
    }
}
