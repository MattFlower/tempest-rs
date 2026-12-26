//! ptrack issue references: `ptrack:TEM-9`, or the address of an issue's page
//! (`http://localhost:7878/issue/TEM-9`). ptrack is self-hosted, so its
//! address is a setting and nothing in an issue's address says "ptrack":
//! whoever fetches the issue checks that the address is the connected
//! server's. Talking to ptrack is the `tempest-linear` crate's.

use super::{IssueRef, IssueSource, linear};

/// A web address taken apart: the server's part, with scheme and host in
/// lowercase and a default port left out, and what follows it.
fn split_address(text: &str) -> Option<(String, &str)> {
    let (scheme, rest) = text.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    // `[::1]:7878` has colons of its own.
    let (host, port) = match authority.rfind(':') {
        Some(colon) if !authority[colon..].contains(']') => {
            (&authority[..colon], Some(authority[colon + 1..].parse::<u16>().ok()?))
        }
        _ => (authority, None),
    };
    let named = |host: &str| {
        !host.is_empty()
            && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    };
    let host = match host.strip_prefix('[').and_then(|host| host.strip_suffix(']')) {
        // The same address can be written with its zeros or without.
        Some(address) => format!("[{}]", address.parse::<std::net::Ipv6Addr>().ok()?),
        None => named(host).then(|| host.to_ascii_lowercase())?,
    };
    if port == Some(0) {
        return None;
    }
    let server = match port.filter(|port| *port != default_port) {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    };
    Some((server, path))
}

/// The address of a ptrack server as it was typed or pasted, in the one form
/// it is kept and compared in. The address of one of its pages will do.
pub fn normalize_address(text: &str) -> Result<String, String> {
    const EXPECTED: &str =
        "Enter the address of your ptrack server, starting with http:// or https://";
    let (server, path) = split_address(text.trim()).ok_or_else(|| format!("{EXPECTED}."))?;
    let first = path.split(['/', '?', '#']).find(|part| !part.is_empty());
    match first {
        None | Some("issue" | "graphql" | "mcp") => Ok(server),
        Some(_) => Err(format!("{EXPECTED}, without a path after it.")),
    }
}

/// Where an issue's page is on the server at `address`.
pub fn issue_url(address: &str, identifier: &str) -> String {
    format!("{address}/issue/{identifier}")
}

/// The server and identifier in an issue's address, unchecked. It could be
/// any server's.
fn issue_address(text: &str) -> Option<(String, &str)> {
    let (server, path) = split_address(text)?;
    if matches!(server.as_str(), "https://linear.app" | "http://linear.app") {
        return None;
    }
    let mut parts = path.split(['?', '#']).next()?.strip_prefix("/issue/")?.split('/');
    let identifier = parts.next()?;
    parts.all(str::is_empty).then_some((server, identifier))
}

/// The server part of an issue's address.
pub fn url_address(url: &str) -> Option<String> {
    issue_address(url.trim()).map(|(server, _)| server)
}

/// Parse an identifier known to be ptrack's (`TEM-9`, any case) or the
/// address of an issue's page.
pub fn parse_ptrack_target(text: &str) -> Option<IssueRef> {
    let text = text.trim();
    let (workspace, identifier) = match issue_address(text) {
        Some((server, identifier)) => (Some(server), identifier),
        None => (None, text),
    };
    let (identifier, number) = linear::parse_identifier(identifier)?;
    Some(IssueRef {
        source: IssueSource::Ptrack,
        repo_slug: None,
        number,
        identifier: Some(identifier),
        workspace,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_kept_in_one_form() {
        for (typed, kept) in [
            ("http://localhost:7878", "http://localhost:7878"),
            (" HTTP://LocalHost:7878/ ", "http://localhost:7878"),
            ("https://Tracker.example.com:443", "https://tracker.example.com"),
            ("http://mini.local:80/", "http://mini.local"),
            ("https://tracker.example.com:80", "https://tracker.example.com:80"),
            ("http://[::1]:7878/graphql", "http://[::1]:7878"),
            ("http://[0:0:0:0:0:0:0:1]:7878", "http://[::1]:7878"),
            ("http://[FD00::0A]", "http://[fd00::a]"),
            ("http://localhost:7878/issue/TEM-9?x=1", "http://localhost:7878"),
            ("http://localhost:7878/mcp", "http://localhost:7878"),
        ] {
            assert_eq!(normalize_address(typed).as_deref(), Ok(kept), "{typed:?}");
        }
        for bad in [
            "",
            "localhost:7878",
            "ftp://localhost",
            "http://",
            "http://:7878",
            "http://localhost:port",
            "http://localhost:0",
            "http://localhost:99999",
            "http://me:secret@localhost:7878",
            "http://local host",
            "http://[nope]:1",
            "https://example.com/tracker",
        ] {
            assert!(normalize_address(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn parses_identifiers_and_issue_addresses() {
        let parsed = |text: &str| {
            parse_ptrack_target(text).map(|r| (r.source, r.identifier.unwrap(), r.workspace))
        };
        let tem9 = |server: Option<&str>| {
            Some((IssueSource::Ptrack, "TEM-9".to_owned(), server.map(str::to_owned)))
        };
        assert_eq!(parsed(" tem-9 "), tem9(None));
        for address in [
            "http://localhost:7878/issue/TEM-9",
            "http://LOCALHOST:7878/issue/tem-9/",
            "http://localhost:7878/issue/TEM-9?tab=1#comment",
        ] {
            assert_eq!(parsed(address), tem9(Some("http://localhost:7878")), "{address:?}");
        }
        assert_eq!(
            url_address("https://tracker.example.com/issue/TEM-9").as_deref(),
            Some("https://tracker.example.com")
        );
        for bad in [
            "",
            "42",
            "http://localhost:7878",
            "http://localhost:7878/issue/",
            "http://localhost:7878/issue/9",
            "http://localhost:7878/issue/TEM-9/more",
            "http://localhost:7878/acme/issue/TEM-9",
            "https://linear.app/issue/TEM-9",
            "https://linear.app/acme/issue/TEM-9",
            "https://github.com/o/r/issues/9",
        ] {
            assert_eq!(parsed(bad), None, "{bad:?}");
        }
    }
}
