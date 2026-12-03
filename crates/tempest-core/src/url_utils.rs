//! Turning what is typed into the browser's address field into an address.

use std::sync::LazyLock;

use regex::Regex;

static SCHEME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[a-z][a-z0-9+.-]*://").unwrap());
static BARE_SCHEME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(about|file|data|javascript|chrome|view-source):").unwrap());
static LOCALHOST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^localhost(:\d+)?(/.*)?$").unwrap());
static IPV4: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d{1,3}\.){3}\d{1,3}(:\d+)?(/.*)?$").unwrap());
static HOST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)*\.[a-z]{2,}$")
        .unwrap()
});

/// Percent-encode a search query as JavaScript's `encodeURIComponent` does.
fn encode_component(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Where a search for these words is.
pub fn search_url(query: &str) -> String {
    format!("https://www.google.com/search?q={}", encode_component(query))
}

/// The address to go to for what was typed: an address is kept (with
/// `https://` added to a bare host), anything else becomes a search.
pub fn resolve_omnibox_input(raw: &str) -> String {
    let input = raw.trim();
    if input.is_empty() || SCHEME.is_match(input) || BARE_SCHEME.is_match(input) {
        return input.to_owned();
    }
    if input.contains(char::is_whitespace) {
        return search_url(input);
    }
    let host = input.split(['/', '?', '#', ':']).next().unwrap_or_default();
    if LOCALHOST.is_match(input) || IPV4.is_match(input) || HOST.is_match(host) {
        return format!("https://{input}");
    }
    search_url(input)
}

/// The address of a local file. Characters an address cannot hold as
/// they are (a space, a `#`, anything not ASCII) are percent-encoded.
pub fn file_url(path: &str) -> String {
    let mut url = String::from("file://");
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.~!$&'()*+,;=:@".contains(&byte) {
            url.push(byte as char);
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    url
}

/// Convert a local `file:///...` URL back into an absolute path, stripping any
/// query or fragment and percent-decoding bytes. Returns `None` for non-`file:`
/// URLs or non-absolute paths.
pub fn file_url_to_path(url: &str) -> Option<std::path::PathBuf> {
    let rest = url.trim().strip_prefix("file://")?;
    let path_part = rest.split(['?', '#']).next().unwrap_or_default();
    let decoded = percent_decode(path_part);
    decoded.starts_with('/').then(|| std::path::PathBuf::from(decoded))
}

/// What a repository cloned from an address is called: the last part of
/// the address, without `.git`. As tempest2 names it.
pub fn repo_name_from_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let name = trimmed.rsplit(['/', ':']).next().unwrap_or_default();
    // A name for a folder: never one that means "here" or "up".
    if name.is_empty() || name == "." || name == ".." || name.starts_with('-') {
        "repo".to_owned()
    } else {
        name.to_owned()
    }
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

/// Whether the browser pane will go to an address: web pages and local
/// files only, never a script.
pub fn is_navigable(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    ["http://", "https://", "file://", "about:blank"].iter().any(|prefix| lower.starts_with(prefix))
}

/// The host of an address, for a tab's label.
pub fn host_of(url: &str) -> Option<&str> {
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?.split(':').next()?;
    (!host.is_empty()).then_some(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clone_is_named_after_the_end_of_its_address() {
        assert_eq!(repo_name_from_url("https://github.com/owner/app.git"), "app");
        assert_eq!(repo_name_from_url("git@github.com:owner/app.git"), "app");
        assert_eq!(repo_name_from_url("https://example.com/owner/app/"), "app");
        assert_eq!(repo_name_from_url("host:app"), "app");
        assert_eq!(repo_name_from_url(""), "repo");
        assert_eq!(repo_name_from_url("https://example.com/owner/.."), "repo");
        assert_eq!(repo_name_from_url("host:."), "repo");
    }

    #[test]
    fn typed_text_becomes_an_address_or_a_search() {
        let resolve = resolve_omnibox_input;
        assert_eq!(resolve(""), "");
        assert_eq!(resolve("  https://example.com/a b  "), "https://example.com/a b");
        assert_eq!(resolve("HTTP://Example.com"), "HTTP://Example.com");
        assert_eq!(resolve("about:blank"), "about:blank");
        assert_eq!(resolve("file:///tmp/x.html"), "file:///tmp/x.html");
        assert_eq!(resolve("example.com"), "https://example.com");
        assert_eq!(resolve("docs.rs/regex?x=1#top"), "https://docs.rs/regex?x=1#top");
        assert_eq!(resolve("example.com:8080/path"), "https://example.com:8080/path");
        assert_eq!(resolve("localhost:3000/app"), "https://localhost:3000/app");
        assert_eq!(resolve("LOCALHOST"), "https://LOCALHOST");
        assert_eq!(resolve("192.168.1.10:8080"), "https://192.168.1.10:8080");
        // Not addresses: searched for.
        assert_eq!(resolve("rust gpui"), "https://www.google.com/search?q=rust%20gpui");
        assert_eq!(resolve("what is a.b?"), "https://www.google.com/search?q=what%20is%20a.b%3F");
        assert_eq!(resolve("main.rs1"), "https://www.google.com/search?q=main.rs1");
        assert_eq!(resolve("-bad.com"), "https://www.google.com/search?q=-bad.com");
        assert_eq!(resolve("café"), "https://www.google.com/search?q=caf%C3%A9");
        assert_eq!(resolve("localhostess"), "https://www.google.com/search?q=localhostess");
    }

    #[test]
    fn only_pages_and_files_are_gone_to() {
        for url in ["https://example.com", "HTTP://x", "file:///tmp/a.html", "about:blank"] {
            assert!(is_navigable(url), "{url}");
        }
        for url in ["javascript:alert(1)", "data:text/html,x", "ftp://x", "", "example.com"] {
            assert!(!is_navigable(url), "{url}");
        }
        assert_eq!(host_of("https://user@docs.rs:443/regex"), Some("docs.rs"));
        assert_eq!(file_url("/tmp/a b/c#1 é.md"), "file:///tmp/a%20b/c%231%20%C3%A9.md");
        assert_eq!(file_url("/plain/path.html"), "file:///plain/path.html");
        assert_eq!(host_of("file:///tmp/a.html"), None);
        assert_eq!(host_of("nothing"), None);
    }
}
