//! Origin classification, navigation policy, and JavaScript evaluation rules
//! for agent-driven browser tabs.
//!
//! By default an agent may only drive local development origins (`localhost`,
//! `127.0.0.1`, `[::1]`, `*.localhost`) plus origins explicitly allowlisted in
//! settings or handed back by the user at the end of a `UserDriving` handoff.

use std::collections::BTreeSet;

use crate::config::{BrowserAutomationConfig, BrowserOriginPolicy, McpToolConfig};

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
/// worktrees strictly to `allowed_loopback_ports` (the worktree's own active
/// forwarded local ports) so a remote host's page or agent can never reach
/// unforwarded services on this Mac's loopback or another host's forwards.
pub fn check_agent_origin_with_loopback_scope(
    url: &str,
    tab_allowed_origins: &BTreeSet<String>,
    config: Option<&BrowserAutomationConfig>,
    allowed_loopback_ports: Option<&BTreeSet<u16>>,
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
    if origin.is_local_dev() {
        if let Some(allowed_ports) = allowed_loopback_ports {
            let port = origin.effective_port();
            if allowed_ports.contains(&port) {
                return OriginDecision::Allowed;
            }
            return OriginDecision::Denied {
                reason: format!(
                    "Loopback port {port} is not forwarded for this SSH host worktree. Agents on SSH hosts may only access their own forwarded local ports."
                ),
            };
        }
        return OriginDecision::Allowed;
    }
    let resolved = BrowserAutomationConfig::resolve(config);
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
    fn host_loopback_scope_restricts_loopback_to_forwarded_ports_even_with_any_policy() {
        let allowed_ports = BTreeSet::from([41000u16]);
        let any_cfg = BrowserAutomationConfig {
            origin_policy: Some(BrowserOriginPolicy::Any),
            ..Default::default()
        };
        assert!(
            check_agent_origin_with_loopback_scope(
                "http://localhost:41000/app",
                &BTreeSet::new(),
                Some(&any_cfg),
                Some(&allowed_ports),
            )
            .is_allowed()
        );
        assert!(
            check_agent_origin_with_loopback_scope(
                "http://127.0.0.1:41000/",
                &BTreeSet::new(),
                None,
                Some(&allowed_ports),
            )
            .is_allowed()
        );
        assert!(
            !check_agent_origin_with_loopback_scope(
                "http://localhost:3000/",
                &BTreeSet::new(),
                Some(&any_cfg),
                Some(&allowed_ports),
            )
            .is_allowed()
        );
        assert!(
            !check_agent_origin_with_loopback_scope(
                "http://127.0.0.1:5432/",
                &BTreeSet::new(),
                None,
                Some(&allowed_ports),
            )
            .is_allowed()
        );
    }
}
