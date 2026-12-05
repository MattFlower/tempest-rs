//! Origin classification, navigation policy, and JavaScript evaluation rules
//! for agent-driven browser tabs.
//!
//! By default an agent may only drive local development origins (`localhost`,
//! `127.0.0.1`, `[::1]`, `*.localhost`) plus origins explicitly allowlisted in
//! settings or handed back by the user at the end of a `UserDriving` handoff.

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, Ipv6Addr};

use crate::config::{BrowserAutomationConfig, BrowserOriginPolicy, McpToolConfig};

/// One confirmed active forwarded local listener on this Mac that a host
/// worktree's browser tab is permitted to contact.
///
/// Tracks exact confirmed address families so an IPv4-only tunnel never grants
/// access to `[::1]:<port>` (or `localhost:<port>`, which may resolve to `::1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AllowedLoopbackEndpoint {
    pub port: u16,
    pub ipv4: bool,
    pub ipv6: bool,
}

impl AllowedLoopbackEndpoint {
    pub const fn new(port: u16, ipv4: bool, ipv6: bool) -> Self {
        Self { port, ipv4, ipv6 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoopbackHostKind {
    NotLoopback,
    /// Strictly canonical `127.0.0.1` (exact dotted-decimal string).
    CanonicalIpv4,
    /// Strictly canonical `[::1]`.
    CanonicalIpv6,
    /// Strictly canonical `localhost` (no subdomain, no trailing dot).
    CanonicalLocalhost,
    /// Any other loopback or unspecified spelling (`127.0.0.2`, `0.0.0.0`,
    /// `[::]`, `[::ffff:127.0.0.1]`, `[::ffff:7f00:1]`, `foo.localhost`,
    /// `localhost.`, integer/octal/hex IPv4 forms like `2130706433` or
    /// `0x7f000001`, shorthand `127.1`, non-canonical IPv6 `[0:0:0:0:0:0:0:1]`).
    /// Always denied under loopback confinement, even with `OriginPolicy::Any`.
    OtherLoopbackOrUnspecified,
}

/// Parse a WHATWG/inet_aton-style IPv4 host (1..=4 dot-separated parts in
/// decimal, `0x` hex, or leading-`0` octal). Trailing dot is ignored.
fn parse_whatwg_ipv4(raw: &str) -> Option<Ipv4Addr> {
    let trimmed = raw.strip_suffix('.').unwrap_or(raw);
    if trimmed.is_empty() {
        return None;
    }
    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let mut nums = Vec::with_capacity(parts.len());
    for part in &parts {
        if part.is_empty() {
            return None;
        }
        let val = if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
            if hex.is_empty() {
                return None;
            }
            u64::from_str_radix(hex, 16).ok()?
        } else if part.len() > 1 && part.starts_with('0') {
            u64::from_str_radix(&part[1..], 8).ok()?
        } else {
            part.parse::<u64>().ok()?
        };
        nums.push(val);
    }
    let last = *nums.last()?;
    let limit = 1u64 << (8 * (5 - nums.len()));
    if last >= limit {
        return None;
    }
    for &n in &nums[..nums.len() - 1] {
        if n > 255 {
            return None;
        }
    }
    let mut ip: u32 = last as u32;
    for (idx, &n) in nums[..nums.len() - 1].iter().enumerate() {
        ip |= (n as u32) << (8 * (3 - idx));
    }
    Some(Ipv4Addr::from(ip))
}

fn is_loopback_or_unspecified_v4(v4: Ipv4Addr) -> bool {
    v4.is_loopback() || v4.is_unspecified()
}

fn is_loopback_or_unspecified_v6(v6: Ipv6Addr) -> bool {
    if v6.is_loopback() || v6.is_unspecified() {
        return true;
    }
    if let Some(v4) = v6.to_ipv4_mapped().or_else(|| v6.to_ipv4()) {
        return is_loopback_or_unspecified_v4(v4);
    }
    false
}

/// Classify a lowercased host string (as parsed by [`Origin::parse`]) for
/// loopback confinement.
fn classify_loopback_host(host: &str) -> LoopbackHostKind {
    if host == "127.0.0.1" {
        return LoopbackHostKind::CanonicalIpv4;
    }
    if host == "[::1]" {
        return LoopbackHostKind::CanonicalIpv6;
    }
    if host == "localhost" {
        return LoopbackHostKind::CanonicalLocalhost;
    }
    let stripped = host.trim_end_matches('.');
    if stripped == "localhost" || stripped.ends_with(".localhost") {
        return LoopbackHostKind::OtherLoopbackOrUnspecified;
    }
    if let Some(inner) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        if let Ok(v6) = inner.parse::<Ipv6Addr>()
            && is_loopback_or_unspecified_v6(v6)
        {
            return LoopbackHostKind::OtherLoopbackOrUnspecified;
        }
        return LoopbackHostKind::NotLoopback;
    }
    if let Some(v4) = parse_whatwg_ipv4(host)
        && is_loopback_or_unspecified_v4(v4)
    {
        return LoopbackHostKind::OtherLoopbackOrUnspecified;
    }
    LoopbackHostKind::NotLoopback
}

/// Static default-deny WebKit `WKContentRuleList` JSON installed synchronously
/// on revocation so a live page loses network access BEFORE an SSH listener is
/// released.
pub const WEBKIT_DENY_ALL_RULE_LIST_JSON: &str =
    r#"[{"trigger":{"url-filter":".*"},"action":{"type":"block"}}]"#;

/// Check whether `url` is permitted under a confined SSH host tab's strict
/// destination allowlist: ONLY confirmed active forwarded loopback endpoints
/// (`scope`) plus explicitly approved non-loopback origins (`extra_allowed_origins`)
/// are allowed. Any other literal loopback, alternative loopback spelling, or
/// arbitrary DNS hostname (which could resolve to Mac loopback) is denied.
pub fn check_host_tab_destination(
    url: &str,
    scope: &[AllowedLoopbackEndpoint],
    extra_allowed_origins: &BTreeSet<String>,
) -> OriginDecision {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("about:blank") {
        return OriginDecision::Allowed;
    }
    let Some((scheme_raw, rest)) = trimmed.split_once("://") else {
        return OriginDecision::Denied {
            reason: format!("Refusing unsupported address {trimmed:?} on a confined SSH host tab."),
        };
    };
    let scheme = scheme_raw.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "ws" | "wss") {
        return OriginDecision::Denied {
            reason: format!(
                "Scheme {scheme}:// is not allowed on a confined SSH host browser tab."
            ),
        };
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') || authority.contains('\\') {
        return OriginDecision::Denied {
            reason: format!("Refusing unsafe authority in {trimmed:?}."),
        };
    }
    let (host, port_opt) = if let Some(after_open) = authority.strip_prefix('[') {
        let Some((ipv6, after_close)) = after_open.split_once(']') else {
            return OriginDecision::Denied {
                reason: format!("Refusing malformed bracketed host in {trimmed:?}."),
            };
        };
        let Some(port) = parse_optional_port(after_close) else {
            return OriginDecision::Denied {
                reason: format!("Refusing malformed port in {trimmed:?}."),
            };
        };
        (format!("[{}]", ipv6.to_ascii_lowercase()), port)
    } else {
        let (h, p) = match authority.rsplit_once(':') {
            Some((h, p)) => {
                let Some(parsed_port) = parse_port(p) else {
                    return OriginDecision::Denied {
                        reason: format!("Refusing malformed port in {trimmed:?}."),
                    };
                };
                (h, Some(parsed_port))
            }
            None => (authority, None),
        };
        (h.to_ascii_lowercase(), p)
    };

    let kind = classify_loopback_host(&host);
    let port =
        port_opt.unwrap_or(if matches!(scheme.as_str(), "https" | "wss") { 443 } else { 80 });
    if kind != LoopbackHostKind::NotLoopback {
        let allowed = match kind {
            LoopbackHostKind::CanonicalIpv4 => scope.iter().any(|e| e.port == port && e.ipv4),
            LoopbackHostKind::CanonicalIpv6 => scope.iter().any(|e| e.port == port && e.ipv6),
            LoopbackHostKind::CanonicalLocalhost => {
                scope.iter().any(|e| e.port == port && e.ipv4 && e.ipv6)
            }
            LoopbackHostKind::OtherLoopbackOrUnspecified => false,
            LoopbackHostKind::NotLoopback => unreachable!(),
        };
        if allowed {
            return OriginDecision::Allowed;
        }
        return OriginDecision::Denied {
            reason: format!(
                "Loopback destination {host}:{port} is not an active forwarded listener for this SSH host worktree."
            ),
        };
    }

    // Non-loopback host: ONLY allowed if explicitly approved in `extra_allowed_origins`
    // so an arbitrary DNS hostname resolving to Mac loopback (e.g. localtest.me) can
    // never bypass confinement.
    let http_scheme = if matches!(scheme.as_str(), "https" | "wss") { "https" } else { "http" };
    let default_port = if http_scheme == "https" { 443 } else { 80 };
    let canon = if port == default_port {
        format!("{http_scheme}://{host}")
    } else {
        format!("{http_scheme}://{host}:{port}")
    };
    if extra_allowed_origins.contains(&canon) {
        return OriginDecision::Allowed;
    }
    OriginDecision::Denied {
        reason: format!(
            "Destination {canon} is not in this SSH host tab's active forwarded endpoints or approved origins (unapproved hostnames are blocked to prevent DNS-to-loopback pivots)."
        ),
    }
}

fn escape_webkit_filter_literal(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 8);
    for ch in raw.chars() {
        if matches!(ch, '.' | '[' | ']' | '(' | ')' | '+' | '*' | '?' | '^' | '$' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Append WebKit-valid `ignore-previous-rules` entries for one exact
/// `(scheme, host, port_suffix)` without using regex alternation (`|`) or
/// counted repetitions (`{m,n}`), which WebKit's `URLFilterParser` rejects.
fn push_webkit_allow_rules(
    rules: &mut Vec<serde_json::Value>,
    scheme: &str,
    escaped_host: &str,
    port_suffix: &str,
) {
    for tail in ["$", "/.*", "\\?.*", "#.*"] {
        rules.push(serde_json::json!({
            "trigger": {
                "url-filter": format!("^{scheme}://{escaped_host}{port_suffix}{tail}")
            },
            "action": { "type": "ignore-previous-rules" }
        }));
    }
}

/// Build a strict default-deny WebKit `WKContentRuleList` JSON document using
/// only syntax accepted by WebKit's `URLFilterParser` (no `|` alternation, no
/// `{m,n}` repetitions).
///
/// Blocks ALL network requests (including DNS aliases resolving to Mac loopback)
/// except the exact confirmed active forwarded `(family, port)` endpoints in
/// `scope` plus any explicitly approved non-loopback origins in
/// `extra_allowed_origins`.
pub fn webkit_loopback_rule_list_json(
    scope: &[AllowedLoopbackEndpoint],
    extra_allowed_origins: &BTreeSet<String>,
) -> String {
    let mut rules: Vec<serde_json::Value> = vec![serde_json::json!({
        "trigger": { "url-filter": ".*" },
        "action": { "type": "block" }
    })];

    let mut allow_endpoint = |escaped_host: &str, port: u16| {
        let explicit = format!(":{port}");
        for scheme in ["http", "https", "ws", "wss"] {
            push_webkit_allow_rules(&mut rules, scheme, escaped_host, &explicit);
        }
        if port == 80 {
            push_webkit_allow_rules(&mut rules, "http", escaped_host, "");
            push_webkit_allow_rules(&mut rules, "ws", escaped_host, "");
        } else if port == 443 {
            push_webkit_allow_rules(&mut rules, "https", escaped_host, "");
            push_webkit_allow_rules(&mut rules, "wss", escaped_host, "");
        }
    };

    for ep in scope {
        if ep.ipv4 {
            allow_endpoint(r"127\.0\.0\.1", ep.port);
        }
        if ep.ipv6 {
            allow_endpoint(r"\[::1\]", ep.port);
        }
        if ep.ipv4 && ep.ipv6 {
            allow_endpoint("localhost", ep.port);
        }
    }

    for raw_origin in extra_allowed_origins {
        let Some(origin) = Origin::parse(raw_origin) else {
            continue;
        };
        if classify_loopback_host(&origin.host) != LoopbackHostKind::NotLoopback {
            continue;
        }
        let escaped_host = escape_webkit_filter_literal(&origin.host);
        let port_suffix = origin.port.map(|p| format!(":{p}")).unwrap_or_default();
        let ws_scheme = if origin.scheme == "https" { "wss" } else { "ws" };
        push_webkit_allow_rules(&mut rules, &origin.scheme, &escaped_host, &port_suffix);
        push_webkit_allow_rules(&mut rules, ws_scheme, &escaped_host, &port_suffix);
    }

    serde_json::to_string(&rules).unwrap_or_else(|_| WEBKIT_DENY_ALL_RULE_LIST_JSON.to_owned())
}

/// Parsed HTTP(S) origin (`scheme://host[:port]`) normalized for comparison.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Origin {
    pub scheme: String,
    pub host: String,
    /// Explicit port when different from the scheme's default (`80` / `443`).
    pub port: Option<u16>,
}

impl Origin {
    /// Parse an `http://` or `https://` URL (or bare origin) into its canonical
    /// [`Origin`]. Rejects userinfo (`user:pass@`), whitespace, control characters,
    /// empty hosts, invalid ports, and non-HTTP(S) schemes.
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
        {
            return None;
        }
        let (scheme_raw, rest) = trimmed.split_once("://")?;
        let scheme = scheme_raw.to_ascii_lowercase();
        if !matches!(scheme.as_str(), "http" | "https") {
            return None;
        }
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        if authority.is_empty() || authority.contains('@') || authority.contains('\\') {
            return None;
        }
        let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
            let (ipv6, after_close) = after_open.split_once(']')?;
            if ipv6.is_empty()
                || !ipv6.bytes().all(|b| b.is_ascii_hexdigit() || matches!(b, b':' | b'.'))
            {
                return None;
            }
            let port = parse_optional_port(after_close)?;
            (format!("[{}]", ipv6.to_ascii_lowercase()), port)
        } else {
            let (host_raw, port_raw) = match authority.rsplit_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (authority, None),
            };
            if host_raw.is_empty()
                || host_raw.contains(':')
                || !host_raw.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
            {
                return None;
            }
            let port = match port_raw {
                Some(p) => Some(parse_port(p)?),
                None => None,
            };
            (host_raw.to_ascii_lowercase(), port)
        };

        let normalized_port = match (scheme.as_str(), port) {
            ("http", Some(80)) | ("https", Some(443)) => None,
            (_, other) => other,
        };
        Some(Self { scheme, host, port: normalized_port })
    }

    /// Canonical `scheme://host[:port]` string.
    pub fn canonical(&self) -> String {
        match self.port {
            Some(port) => format!("{}://{}:{port}", self.scheme, self.host),
            None => format!("{}://{}", self.scheme, self.host),
        }
    }

    /// Host (and non-default port) formatted for user-facing labels like
    /// `"Hand back to agent (allows staging.myapp.com)"`.
    pub fn display_host(&self) -> String {
        match self.port {
            Some(port) => format!("{}:{port}", self.host),
            None => self.host.clone(),
        }
    }

    /// Effective TCP port (explicit port, or default `80` / `443`).
    pub fn effective_port(&self) -> u16 {
        self.port.unwrap_or_else(|| if self.scheme == "https" { 443 } else { 80 })
    }

    /// True for loopback / local development hosts (`localhost`, `*.localhost`,
    /// `127.0.0.1`, `[::1]`).
    pub fn is_local_dev(&self) -> bool {
        self.host == "localhost"
            || self.host.ends_with(".localhost")
            || self.host == "127.0.0.1"
            || self.host == "[::1]"
    }
}

fn parse_optional_port(after_close: &str) -> Option<Option<u16>> {
    if after_close.is_empty() {
        Some(None)
    } else if let Some(port_raw) = after_close.strip_prefix(':') {
        Some(Some(parse_port(port_raw)?))
    } else {
        None
    }
}

fn parse_port(raw: &str) -> Option<u16> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port: u16 = raw.parse().ok()?;
    (port > 0).then_some(port)
}

/// Canonical `scheme://host[:port]` for an HTTP(S) URL, or `None` if invalid.
pub fn canonical_origin(url: &str) -> Option<String> {
    Origin::parse(url).map(|origin| origin.canonical())
}

/// Whether `url` is a local development origin (`http`/`https` on `localhost`,
/// `*.localhost`, `127.0.0.1`, or `[::1]`).
pub fn is_local_dev_origin(url: &str) -> bool {
    Origin::parse(url).is_some_and(|origin| origin.is_local_dev())
}

/// Whether an agent may initiate navigation to `url` at all (before origin checks):
/// only `http://`, `https://`, or `about:blank`. Never `file://`, `javascript:`,
/// `data:`, `blob:`, or external app schemes.
pub fn is_agent_navigable(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.eq_ignore_ascii_case("about:blank") {
        return true;
    }
    Origin::parse(trimmed).is_some()
}

/// Decision for a main-frame navigation on an `AgentDriving` tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OriginDecision {
    Allowed,
    Denied { reason: String },
}

impl OriginDecision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed)
    }
}

/// Check whether an `AgentDriving` tab is allowed to navigate to or load `url`.
pub fn check_agent_origin(
    url: &str,
    tab_allowed_origins: &BTreeSet<String>,
    config: Option<&BrowserAutomationConfig>,
) -> OriginDecision {
    check_agent_origin_with_loopback_scope(url, tab_allowed_origins, config, None)
}

/// Like [`check_agent_origin`], optionally confining loopback access on SSH host
/// worktrees strictly to `allowed_loopback` (the worktree's own confirmed active
/// forwarded local listeners, with exact address families) so a remote host's
/// page or agent can never reach unforwarded services on this Mac's loopback
/// or another host's forwards — even under `BrowserOriginPolicy::Any`.
pub fn check_agent_origin_with_loopback_scope(
    url: &str,
    tab_allowed_origins: &BTreeSet<String>,
    config: Option<&BrowserAutomationConfig>,
    allowed_loopback: Option<&[AllowedLoopbackEndpoint]>,
) -> OriginDecision {
    let trimmed = url.trim();
    if trimmed.eq_ignore_ascii_case("about:blank") {
        return OriginDecision::Allowed;
    }
    let Some(origin) = Origin::parse(trimmed) else {
        return OriginDecision::Denied {
            reason: format!(
                "Refusing navigation to unsupported or unsafe address {trimmed:?}; agent tabs only allow http://, https://, and about:blank."
            ),
        };
    };
    let resolved = BrowserAutomationConfig::resolve(config);
    if let Some(scope) = allowed_loopback {
        // On confined SSH host tabs, ALWAYS enforce the strict destination
        // allowlist (confirmed active forwarded endpoints + explicitly approved
        // non-loopback origins) — never letting `OriginPolicy::Any` admit an
        // arbitrary DNS hostname that could resolve to Mac loopback.
        let mut combined = tab_allowed_origins.clone();
        for origin in &resolved.allowed_origins {
            combined.insert(origin.clone());
        }
        return check_host_tab_destination(trimmed, scope, &combined);
    }
    if origin.is_local_dev() {
        return OriginDecision::Allowed;
    }
    if resolved.origin_policy == BrowserOriginPolicy::Any {
        return OriginDecision::Allowed;
    }
    let canon = origin.canonical();
    if tab_allowed_origins.contains(&canon)
        || resolved.allowed_origins.iter().any(|allowed| allowed == &canon)
    {
        return OriginDecision::Allowed;
    }
    OriginDecision::Denied {
        reason: format!(
            "Origin {canon} is not allowed for agent-driven browsing. By default agents may only access local development origins (localhost, 127.0.0.1, [::1], *.localhost). Use browser_request_user to hand the tab to the user for login/approval, or add {canon} to browserAutomation.allowedOrigins in Settings."
        ),
    }
}

/// Check whether `browser_eval` is permitted on `url` under the current settings.
///
/// Per design §5: `browser_eval` is allowed on localhost/loopback origins of
/// isolated agent tabs by default (unless `mcpTools.browserControl` or
/// `mcpTools.browserEval` is explicitly `false`). Non-localhost origins require
/// `browserAutomation.evalOnRemoteOrigins: true`.
pub fn check_eval_allowed(
    url: &str,
    mcp: Option<&McpToolConfig>,
    automation: Option<&BrowserAutomationConfig>,
) -> Result<(), String> {
    if mcp.and_then(|c| c.browser_control) == Some(false) {
        return Err(
            "Browser control tools are disabled in Settings (mcpTools.browserControl).".into()
        );
    }
    if mcp.and_then(|c| c.browser_eval) == Some(false) {
        return Err("browser_eval is disabled in Settings (mcpTools.browserEval).".into());
    }
    if is_local_dev_origin(url) {
        return Ok(());
    }
    let resolved = BrowserAutomationConfig::resolve(automation);
    if resolved.eval_on_remote_origins {
        return Ok(());
    }
    let origin = canonical_origin(url).unwrap_or_else(|| url.to_owned());
    Err(format!(
        "browser_eval is only allowed on localhost/loopback origins by default (current page: {origin}). Enable browserAutomation.evalOnRemoteOrigins in Settings to allow evaluation on approved remote origins."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_normalizes_origins() {
        assert_eq!(
            canonical_origin("http://localhost:3000/app?a=1#h").as_deref(),
            Some("http://localhost:3000")
        );
        assert_eq!(
            canonical_origin("HTTP://LOCALHOST:80/foo").as_deref(),
            Some("http://localhost")
        );
        assert_eq!(
            canonical_origin("https://Example.COM:443/x").as_deref(),
            Some("https://example.com")
        );
        assert_eq!(canonical_origin("http://[::1]:5173/").as_deref(), Some("http://[::1]:5173"));
        assert_eq!(canonical_origin("https://[::1]:443/").as_deref(), Some("https://[::1]"));
        assert_eq!(
            canonical_origin("http://127.0.0.1:8080").as_deref(),
            Some("http://127.0.0.1:8080")
        );
    }

    #[test]
    fn rejects_unsafe_or_malformed_origins() {
        for bad in [
            "",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<h1>hi</h1>",
            "mailto:user@example.com",
            "http://user:pass@localhost:3000/",
            "http://localhost:0/",
            "http://localhost:99999/",
            "http://local host:3000/",
            "http://localhost\\evil.com/",
            "ftp://localhost/",
        ] {
            assert_eq!(Origin::parse(bad), None, "expected reject for {bad:?}");
        }
    }

    #[test]
    fn classifies_local_dev_origins() {
        for local in [
            "http://localhost:3000",
            "https://localhost/app",
            "http://app.localhost:8080",
            "http://127.0.0.1:5173",
            "http://[::1]:3000/test",
        ] {
            assert!(is_local_dev_origin(local), "expected local for {local}");
        }
        for remote in [
            "https://example.com",
            "https://localhost.evil.com",
            "http://127.0.0.2:3000",
            "http://192.168.1.5:3000",
            "file:///tmp/index.html",
        ] {
            assert!(!is_local_dev_origin(remote), "expected non-local for {remote}");
        }
    }

    #[test]
    fn origin_policy_allows_localhost_tab_grants_and_config_allowlist() {
        let mut tab = BTreeSet::new();
        assert!(check_agent_origin("http://localhost:3000/x", &tab, None).is_allowed());
        assert!(check_agent_origin("about:blank", &tab, None).is_allowed());
        assert!(!check_agent_origin("https://staging.myapp.com/app", &tab, None).is_allowed());
        assert!(!check_agent_origin("file:///tmp/test.html", &tab, None).is_allowed());

        // Tab-scoped grant from UserDriving handback.
        tab.insert("https://staging.myapp.com".into());
        assert!(check_agent_origin("https://staging.myapp.com/dashboard", &tab, None).is_allowed());
        assert!(
            !check_agent_origin("https://accounts.google.com/o/oauth2", &tab, None).is_allowed()
        );

        // Config allowlist.
        let cfg = BrowserAutomationConfig {
            allowed_origins: Some(vec!["https://preview.example.com".into()]),
            ..Default::default()
        };
        assert!(
            check_agent_origin("https://preview.example.com/p", &BTreeSet::new(), Some(&cfg))
                .is_allowed()
        );
        assert!(
            !check_agent_origin("https://other.example.com/p", &BTreeSet::new(), Some(&cfg))
                .is_allowed()
        );

        // Explicit `any` policy still blocks `file://` and `javascript:`.
        let any_cfg = BrowserAutomationConfig {
            origin_policy: Some(BrowserOriginPolicy::Any),
            ..Default::default()
        };
        assert!(
            check_agent_origin("https://other.example.com/p", &BTreeSet::new(), Some(&any_cfg))
                .is_allowed()
        );
        assert!(
            !check_agent_origin("file:///etc/passwd", &BTreeSet::new(), Some(&any_cfg))
                .is_allowed()
        );
    }

    #[test]
    fn eval_gating_respects_localhost_default_and_settings() {
        assert!(check_eval_allowed("http://127.0.0.1:3000/", None, None).is_ok());
        assert!(check_eval_allowed("https://staging.myapp.com/", None, None).is_err());

        let disabled_eval = McpToolConfig { browser_eval: Some(false), ..Default::default() };
        assert!(check_eval_allowed("http://localhost:3000/", Some(&disabled_eval), None).is_err());

        let disabled_all = McpToolConfig { browser_control: Some(false), ..Default::default() };
        assert!(check_eval_allowed("http://localhost:3000/", Some(&disabled_all), None).is_err());

        let allow_remote =
            BrowserAutomationConfig { eval_on_remote_origins: Some(true), ..Default::default() };
        assert!(
            check_eval_allowed("https://staging.myapp.com/", None, Some(&allow_remote)).is_ok()
        );
        assert!(
            check_eval_allowed(
                "https://staging.myapp.com/",
                Some(&disabled_eval),
                Some(&allow_remote)
            )
            .is_err()
        );
    }

    #[test]
    fn host_loopback_scope_restricts_loopback_to_forwarded_endpoints_and_families() {
        let dual_stack = vec![AllowedLoopbackEndpoint::new(41000, true, true)];
        let v4_only = vec![AllowedLoopbackEndpoint::new(42000, true, false)];
        let any_cfg = BrowserAutomationConfig {
            origin_policy: Some(BrowserOriginPolicy::Any),
            ..Default::default()
        };

        // Dual-stack confirmed listener allows 127.0.0.1, [::1], and localhost on that port.
        for ok in ["http://localhost:41000/app", "http://127.0.0.1:41000/", "http://[::1]:41000/ws"]
        {
            assert!(
                check_agent_origin_with_loopback_scope(
                    ok,
                    &BTreeSet::new(),
                    Some(&any_cfg),
                    Some(&dual_stack),
                )
                .is_allowed(),
                "expected allowed for {ok}"
            );
        }

        // IPv4-only listener allows 127.0.0.1:<port>, NOT [::1]:<port> or localhost:<port>.
        assert!(
            check_agent_origin_with_loopback_scope(
                "http://127.0.0.1:42000/",
                &BTreeSet::new(),
                Some(&any_cfg),
                Some(&v4_only),
            )
            .is_allowed()
        );
        for family_denied in ["http://[::1]:42000/", "http://localhost:42000/"] {
            assert!(
                !check_agent_origin_with_loopback_scope(
                    family_denied,
                    &BTreeSet::new(),
                    Some(&any_cfg),
                    Some(&v4_only),
                )
                .is_allowed(),
                "expected IPv4-only scope to deny {family_denied}"
            );
        }

        // Alternative/non-canonical loopback spellings, unforwarded ports, AND
        // unapproved DNS aliases (e.g. localtest.me, 127.0.0.1.nip.io) are
        // ALWAYS denied on confined host tabs — even with OriginPolicy::Any.
        let empty = BTreeSet::new();
        for denied in [
            "http://localhost:3000/",
            "http://127.0.0.1:5432/",
            "http://127.0.0.2:41000/",
            "http://0.0.0.0:41000/",
            "http://[::]:41000/",
            "http://[0:0:0:0:0:0:0:1]:41000/",
            "http://[::ffff:127.0.0.1]:41000/",
            "http://[::ffff:7f00:1]:41000/",
            "http://[::ffff:0.0.0.0]:41000/",
            "http://2130706433:41000/",
            "http://0x7f000001:41000/",
            "http://0177.0.0.1:41000/",
            "http://127.1:41000/",
            "http://localhost.:41000/",
            "http://sub.localhost:41000/",
            "http://0:41000/",
            "http://localtest.me:41000/",
            "http://127.0.0.1.nip.io:8080/",
            "https://unapproved.example.com/docs",
        ] {
            assert!(
                !check_agent_origin_with_loopback_scope(
                    denied,
                    &empty,
                    Some(&any_cfg),
                    Some(&dual_stack),
                )
                .is_allowed(),
                "expected confined host scope to deny {denied}"
            );
            assert!(
                !check_host_tab_destination(denied, &dual_stack, &empty).is_allowed(),
                "expected check_host_tab_destination to deny {denied}"
            );
        }

        // Explicitly approved non-loopback origins ARE allowed in both policy and rule list.
        let approved = BTreeSet::from(["https://example.com".to_owned()]);
        assert!(
            check_agent_origin_with_loopback_scope(
                "https://example.com/docs",
                &approved,
                Some(&any_cfg),
                Some(&dual_stack),
            )
            .is_allowed()
        );

        // WebKit content rule list JSON MUST use ONLY WebKit URLFilterParser-supported
        // syntax (zero `|` alternation and zero `{` counted repetitions) and default-deny.
        let rules_json = webkit_loopback_rule_list_json(&v4_only, &approved);
        let parsed: serde_json::Value = serde_json::from_str(&rules_json).unwrap();
        let arr = parsed.as_array().unwrap();
        assert_eq!(arr[0]["trigger"]["url-filter"], ".*");
        assert_eq!(arr[0]["action"]["type"], "block");
        for rule in arr {
            let filter = rule["trigger"]["url-filter"].as_str().unwrap();
            assert!(!filter.contains('|'), "WebKit rejects regex alternation `|`: {filter}");
            assert!(!filter.contains('{'), "WebKit rejects counted repetition `{{}}`: {filter}");
        }
        assert!(arr.iter().any(|r| {
            r["action"]["type"] == "ignore-previous-rules"
                && r["trigger"]["url-filter"]
                    .as_str()
                    .is_some_and(|s| s.contains("127\\.0\\.0\\.1:42000"))
        }));
        assert!(!arr.iter().any(|r| {
            r["action"]["type"] == "ignore-previous-rules"
                && r["trigger"]["url-filter"]
                    .as_str()
                    .is_some_and(|s| s.contains("localhost:42000") || s.contains("\\[::1\\]:42000"))
        }));
        assert!(arr.iter().any(|r| {
            r["action"]["type"] == "ignore-previous-rules"
                && r["trigger"]["url-filter"]
                    .as_str()
                    .is_some_and(|s| s.contains("https://example\\.com"))
        }));
    }
}
