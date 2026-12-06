//! Port forwarding from SSH hosts to this Mac's loopback for the browser pane
//! and agent browser tools.
//!
//! Pure domain logic lives here with no UI dependency: loopback URL parsing and
//! rewriting, local port selection (without opening any listening socket in
//! Tempest), ownership and lifetime tracking, agent security policy, and the
//! supervised `ssh -N -L` carrier in [`ssh`].

pub mod agent;
pub mod ssh;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::browser::policy::AllowedLoopbackEndpoint;
use crate::hosts::parse_host_path;

/// Lowest TCP port an agent is allowed to forward automatically (unprivileged
/// ports only; privileged ports 1..=1023 require explicit human action).
pub const MIN_UNPRIVILEGED_PORT: u16 = 1024;

/// Maximum concurrent port forwards owned by a single worktree.
pub const MAX_FORWARDS_PER_WORKTREE: usize = 16;

/// Maximum concurrent port forwards across the whole Tempest process.
pub const MAX_TOTAL_FORWARDS: usize = 64;

/// Grace period before an unused tab-owned forward is torn down after its last
/// browser tab closes or navigates away.
pub const DEFAULT_GRACE_PERIOD: Duration = Duration::from_secs(15);

/// Maximum automatic reconnect attempts when an `ssh` forward exits
/// unexpectedly while its host is still connected.
pub const MAX_RECONNECT_ATTEMPTS: u32 = 3;

/// Which loopback host spelling a URL used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoopbackHost {
    Localhost,
    Ipv4,
    Ipv6,
}

/// A parsed `http://` or `https://` URL targeting loopback (`localhost`,
/// `127.0.0.1`, or `[::1]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoopbackUrl {
    pub scheme: String,
    pub host: LoopbackHost,
    pub port: u16,
    pub explicit_port: bool,
    /// Path, query, and fragment (everything after the authority, starting with
    /// `/`, `?`, `#`, or empty).
    pub suffix: String,
}

impl LoopbackUrl {
    /// Rewrite this URL to target the forwarded local port on this Mac.
    ///
    /// Preserves `localhost` or `[::1]` only when the tunnel is also bound on
    /// `[::1]`; otherwise uses `127.0.0.1` so `WKWebView` can never resolve
    /// `localhost` to an unrelated IPv6 listener on this Mac.
    pub fn rewrite_for_forward(&self, local_port: u16, ipv6_bound: bool) -> String {
        let host = match (self.host, ipv6_bound) {
            (LoopbackHost::Localhost, true) => "localhost",
            (LoopbackHost::Ipv6, true) => "[::1]",
            _ => "127.0.0.1",
        };
        let default_port = if self.scheme == "https" { 443 } else { 80 };
        if local_port == default_port {
            format!("{}://{host}{}", self.scheme, self.suffix)
        } else {
            format!("{}://{host}:{local_port}{}", self.scheme, self.suffix)
        }
    }
}

/// Parse an `http://` or `https://` loopback URL (`localhost`, `127.0.0.1`, or
/// `[::1]`). Rejects userinfo, whitespace, control characters, backslashes,
/// non-HTTP(S) schemes, and non-loopback hosts.
pub fn parse_loopback_url(raw: &str) -> Option<LoopbackUrl> {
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
    let split_at = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, suffix) = rest.split_at(split_at);
    if authority.is_empty() || authority.contains('@') || authority.contains('\\') {
        return None;
    }
    let default_port = if scheme == "https" { 443 } else { 80 };

    let (host, port_opt) = if let Some(after_open) = authority.strip_prefix('[') {
        let (ipv6, after_close) = after_open.split_once(']')?;
        if ipv6 != "::1" {
            return None;
        }
        let port = if after_close.is_empty() {
            None
        } else {
            let port_raw = after_close.strip_prefix(':')?;
            Some(parse_tcp_port(port_raw)?)
        };
        (LoopbackHost::Ipv6, port)
    } else {
        let (host_raw, port_raw) = match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        };
        if host_raw.contains(':') {
            return None;
        }
        let host_lower = host_raw.to_ascii_lowercase();
        let host = match host_lower.as_str() {
            "localhost" => LoopbackHost::Localhost,
            "127.0.0.1" => LoopbackHost::Ipv4,
            _ => return None,
        };
        let port = match port_raw {
            Some(p) => Some(parse_tcp_port(p)?),
            None => None,
        };
        (host, port)
    };

    Some(LoopbackUrl {
        scheme,
        host,
        port: port_opt.unwrap_or(default_port),
        explicit_port: port_opt.is_some(),
        suffix: suffix.to_owned(),
    })
}

fn parse_tcp_port(raw: &str) -> Option<u16> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port: u16 = raw.parse().ok()?;
    (port > 0).then_some(port)
}

/// Parse user input for the "Forward Port from Host…" dialog: accepts a bare
/// port (`3000`, `:3000`), `localhost:3000`, `127.0.0.1:3000`, `[::1]:3000`,
/// or a full loopback URL (`http://localhost:3000/app`).
pub fn parse_port_input(raw: &str) -> Option<u16> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(port) = parse_tcp_port(trimmed.strip_prefix(':').unwrap_or(trimmed)) {
        return Some(port);
    }
    if let Some(parsed) = parse_loopback_url(trimmed) {
        return Some(parsed.port);
    }
    if !trimmed.contains("://")
        && let Some(parsed) = parse_loopback_url(&format!("http://{trimmed}"))
    {
        return Some(parsed.port);
    }
    None
}

/// Format the local base URL for a forward (`http://localhost:<port>` when IPv6
/// is also bound, else `http://127.0.0.1:<port>`).
pub fn local_base_url(local_port: u16, ipv6_bound: bool) -> String {
    if ipv6_bound {
        format!("http://localhost:{local_port}")
    } else {
        format!("http://127.0.0.1:{local_port}")
    }
}

/// Convert a live forwarded local URL back into the logical remote loopback URL
/// (`http(s)://localhost:<remote_port><suffix>`) for session persistence so a
/// remapped Mac local port is never saved as if it were the host's port.
pub fn rewrite_to_logical_remote_url(local_url: &str, remote_port: u16) -> Option<String> {
    let parsed = parse_loopback_url(local_url)?;
    let default_port = if parsed.scheme == "https" { 443 } else { 80 };
    if remote_port == default_port {
        Some(format!("{}://localhost{}", parsed.scheme, parsed.suffix))
    } else {
        Some(format!("{}://localhost:{remote_port}{}", parsed.scheme, parsed.suffix))
    }
}

/// Human-readable summary of a forward action for agent tool replies and UI
/// notices, calling out clearly when the local port had to be remapped.
pub fn describe_forward_action(
    host: &str,
    remote_port: u16,
    local_port: u16,
    local_url: &str,
    reused: bool,
) -> String {
    let verb = if reused { "Reused forward" } else { "Forwarded" };
    if local_port == remote_port {
        format!("{verb} {host}:127.0.0.1:{remote_port} → {local_url}.")
    } else {
        format!(
            "{verb} {host}:127.0.0.1:{remote_port} → {local_url} (local port {remote_port} was already in use, so port {local_port} was chosen)."
        )
    }
}

/// Probe whether `port` appears unoccupied on this Mac's loopback WITHOUT
/// opening any listening socket inside Tempest: attempts short non-listening
/// `connect()` calls to `127.0.0.1:port` and `[::1]:port`.
///
/// If either connects, something on this Mac is already listening there.
/// `ssh -o ExitOnForwardFailure=yes` remains the authoritative check at bind
/// time (handling `TIME_WAIT` or races).
pub fn is_local_port_unoccupied(port: u16) -> bool {
    if port < MIN_UNPRIVILEGED_PORT {
        return false;
    }
    let timeout = Duration::from_millis(40);
    let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    if TcpStream::connect_timeout(&v4, timeout).is_ok() {
        return false;
    }
    let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&v6, timeout).is_err()
}

/// Choose a free local port in `1024..=65535` that is not in `claimed` and
/// satisfies `is_free`.
///
/// Prefers `remote_port` itself when it is unprivileged and free so
/// `localhost:3000` means the same thing in links and redirects. Otherwise
/// tries nearby ports first (`remote_port + 1..=+32`), then scans `18000..=59999`.
pub fn choose_local_port(
    remote_port: u16,
    claimed: &BTreeSet<u16>,
    mut is_free: impl FnMut(u16) -> bool,
) -> Option<u16> {
    let mut try_port = |port: u16| -> bool {
        port >= MIN_UNPRIVILEGED_PORT && !claimed.contains(&port) && is_free(port)
    };

    if remote_port >= MIN_UNPRIVILEGED_PORT && try_port(remote_port) {
        return Some(remote_port);
    }

    if remote_port >= MIN_UNPRIVILEGED_PORT {
        for offset in 1u16..=32 {
            let Some(candidate) = remote_port.checked_add(offset) else {
                break;
            };
            if try_port(candidate) {
                return Some(candidate);
            }
        }
    }

    const RANGE_START: u32 = 18_000;
    const RANGE_LEN: u32 = 42_000; // 18000..=59999
    let seed = (u32::from(remote_port).wrapping_mul(2654435761)
        ^ (claimed.len() as u32).wrapping_mul(40503))
        % RANGE_LEN;
    for step in 0..RANGE_LEN {
        let candidate = (RANGE_START + ((seed + step) % RANGE_LEN)) as u16;
        if try_port(candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Reason an agent request to start a port forward was refused by policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentForwardError {
    NotHostWorktree,
    DisabledForHost { host: String },
    InvalidPort { port: u16 },
    PrivilegedPort { port: u16 },
    LimitReached { limit: usize, scope: &'static str },
}

impl AgentForwardError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotHostWorktree => "not_a_host_worktree",
            Self::DisabledForHost { .. } => "agent_port_forwards_disabled",
            Self::InvalidPort { .. } => "invalid_port",
            Self::PrivilegedPort { .. } => "privileged_port_forbidden",
            Self::LimitReached { .. } => "forward_limit_reached",
        }
    }

    pub fn status(&self) -> u16 {
        match self {
            Self::NotHostWorktree | Self::InvalidPort { .. } => 400,
            Self::DisabledForHost { .. } | Self::PrivilegedPort { .. } => 403,
            Self::LimitReached { .. } => 429,
        }
    }
}

impl fmt::Display for AgentForwardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotHostWorktree => write!(
                f,
                "Port forwarding is only available for SSH host worktrees; local worktrees already reach this Mac's loopback directly."
            ),
            Self::DisabledForHost { host } => write!(
                f,
                "Agent-started port forwards are turned off for host '{host}'. Enable 'Allow agents to forward ports' in Settings → SSH Hosts, or forward the port manually."
            ),
            Self::InvalidPort { port } => {
                write!(f, "Invalid TCP port {port}: expected 1..=65535.")
            }
            Self::PrivilegedPort { port } => write!(
                f,
                "Agents may only forward unprivileged host ports ({MIN_UNPRIVILEGED_PORT}–65535); port {port} requires forwarding manually."
            ),
            Self::LimitReached { limit, scope } => {
                write!(f, "Reached maximum of {limit} active port forwards ({scope}).")
            }
        }
    }
}

/// Check whether an agent running in `worktree` may automatically start a
/// forward to `remote_port` on its own host's loopback.
///
/// Security rationale:
/// - Scoped strictly to the agent's own host worktree (`ssh://<host>/...`).
/// - Targets only the host's loopback (`127.0.0.1:<port>`), never other hosts.
/// - Restricted to unprivileged ports (`1024..=65535`) so a prompt-injected
///   agent cannot probe privileged system services without human consent.
/// - Can be disabled per host in Settings → SSH Hosts.
pub fn check_agent_forward_policy(
    worktree: &str,
    remote_port: u16,
    host_allows_agent_forwards: bool,
) -> Result<String, AgentForwardError> {
    let Some((machine, _)) = parse_host_path(worktree) else {
        return Err(AgentForwardError::NotHostWorktree);
    };
    if !host_allows_agent_forwards {
        return Err(AgentForwardError::DisabledForHost { host: machine.to_owned() });
    }
    if remote_port == 0 {
        return Err(AgentForwardError::InvalidPort { port: remote_port });
    }
    if remote_port < MIN_UNPRIVILEGED_PORT {
        return Err(AgentForwardError::PrivilegedPort { port: remote_port });
    }
    Ok(machine.to_owned())
}

/// Who asked for a port forward.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ForwardInitiator {
    User,
    Agent { label: String },
}

impl ForwardInitiator {
    pub fn display(&self) -> String {
        match self {
            Self::User => "User".to_owned(),
            Self::Agent { label } => format!("Agent ({label})"),
        }
    }
}

/// Classified error for a port forward, reported plainly to users and agents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForwardError {
    NothingListening { host: String, remote_port: u16 },
    HostUnreachable { host: String, detail: String },
    AuthRequired { host: String, detail: String },
    LocalPortTaken { local_port: u16, detail: String },
    HostForwardingDisabled { host: String, detail: String },
    DisabledForHost { host: String },
    UnsupportedTransport { host: String, detail: String },
    InvalidDestination { host: String, detail: String },
    Cancelled,
    Other { detail: String },
}

impl ForwardError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NothingListening { .. } => "nothing_listening",
            Self::HostUnreachable { .. } => "host_unreachable",
            Self::AuthRequired { .. } => "ssh_auth_required",
            Self::LocalPortTaken { .. } => "local_port_taken",
            Self::HostForwardingDisabled { .. } => "host_forwarding_disabled",
            Self::DisabledForHost { .. } => "agent_port_forwards_disabled",
            Self::UnsupportedTransport { .. } => "unsupported_transport",
            Self::InvalidDestination { .. } => "invalid_ssh_destination",
            Self::Cancelled => "forward_cancelled",
            Self::Other { .. } => "forward_failed",
        }
    }

    pub fn status(&self) -> u16 {
        match self {
            Self::NothingListening { .. } | Self::HostUnreachable { .. } => 502,
            Self::AuthRequired { .. }
            | Self::HostForwardingDisabled { .. }
            | Self::DisabledForHost { .. } => 403,
            Self::LocalPortTaken { .. } | Self::Cancelled => 409,
            Self::UnsupportedTransport { .. } | Self::InvalidDestination { .. } => 400,
            Self::Other { .. } => 500,
        }
    }
}

impl fmt::Display for ForwardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NothingListening { host, remote_port } => {
                write!(f, "Nothing is listening on {host} port {remote_port}.")
            }
            Self::HostUnreachable { host, detail } => {
                if detail.is_empty() {
                    write!(f, "SSH host {host} is unreachable.")
                } else {
                    write!(f, "SSH host {host} is unreachable: {detail}")
                }
            }
            Self::AuthRequired { host, detail } => {
                let extra = if detail.is_empty() { String::new() } else { format!(" ({detail})") };
                write!(
                    f,
                    "SSH to {host} requires authentication (password, key passphrase, or host key check) and cannot prompt in the background{extra}. Load your key in ssh-agent or run `hc machine login {host}` in a terminal."
                )
            }
            Self::LocalPortTaken { local_port, detail } => {
                if detail.is_empty() {
                    write!(f, "Local port {local_port} is already in use on this Mac.")
                } else {
                    write!(f, "Local port {local_port} is already in use on this Mac: {detail}")
                }
            }
            Self::HostForwardingDisabled { host, detail } => {
                if detail.is_empty() {
                    write!(
                        f,
                        "SSH host {host} refused TCP port forwarding (check AllowTcpForwarding in sshd_config)."
                    )
                } else {
                    write!(f, "SSH host {host} refused TCP port forwarding: {detail}")
                }
            }
            Self::DisabledForHost { host } => {
                write!(f, "Agent port forwarding is disabled for {host} in Settings → SSH Hosts.")
            }
            Self::UnsupportedTransport { host, detail } => {
                write!(f, "Port forwarding is not supported for host {host}: {detail}")
            }
            Self::InvalidDestination { host, detail } => {
                write!(f, "Invalid SSH destination for host {host}: {detail}")
            }
            Self::Cancelled => write!(f, "Port forward was cancelled."),
            Self::Other { detail } => write!(f, "Port forward failed: {detail}"),
        }
    }
}

/// Lifecycle state of one port forward.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForwardState {
    Starting,
    Active,
    Reconnecting { attempt: u32 },
    HostDisconnected,
    Broken { error: ForwardError },
}

impl ForwardState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Active => "active",
            Self::Reconnecting { .. } => "reconnecting",
            Self::HostDisconnected => "host_disconnected",
            Self::Broken { .. } => "broken",
        }
    }

    pub fn display_label(&self) -> String {
        match self {
            Self::Starting => "Starting…".to_owned(),
            Self::Active => "Active".to_owned(),
            Self::Reconnecting { attempt } => format!("Reconnecting ({attempt})…"),
            Self::HostDisconnected => "Host disconnected".to_owned(),
            Self::Broken { .. } => "Broken".to_owned(),
        }
    }

    pub fn error_message(&self) -> Option<String> {
        match self {
            Self::Broken { error } => Some(error.to_string()),
            _ => None,
        }
    }
}

/// One port forward owned by a host worktree and an SSH host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortForward {
    pub id: String,
    /// Owning host worktree path (`ssh://<machine>/<path>`).
    pub worktree: String,
    /// herdr-core machine name.
    pub machine: String,
    /// SSH destination (`Machine.target`).
    pub target: String,
    /// Loopback port on the remote host (`127.0.0.1:<remote_port>`).
    pub remote_port: u16,
    /// Loopback port bound on this Mac (`127.0.0.1:<local_port>` and optionally `[::1]`).
    pub local_port: u16,
    /// True when `[::1]:<local_port>` was also bound alongside `127.0.0.1:<local_port>`.
    pub ipv6_bound: bool,
    pub state: ForwardState,
    pub started_by: ForwardInitiator,
    /// Browser tab IDs currently displaying or referencing this forward.
    pub tabs: BTreeSet<String>,
    /// True when started explicitly without a tab (e.g. `tempest browser forward`),
    /// so the idle-tab grace timer does not reap it until stopped, archived, or disconnected.
    pub manual: bool,
    /// When the last tab detached (for non-manual forwards).
    pub idle_since: Option<Instant>,
    /// Optional non-fatal runtime warning (e.g. remote server stopped listening while tunnel stayed up).
    pub runtime_warning: Option<String>,
    /// Monotonic attempt generation bumped on every start/disconnect/reconnect so
    /// stale background completions from earlier attempts are always discarded.
    pub attempt_id: u64,
}

impl PortForward {
    pub fn local_url(&self) -> String {
        local_base_url(self.local_port, self.ipv6_bound)
    }

    pub fn is_remapped(&self) -> bool {
        self.local_port != self.remote_port
    }

    pub fn badge_text(&self) -> String {
        if self.is_remapped() {
            format!("{}:{} → :{}", self.machine, self.remote_port, self.local_port)
        } else {
            format!("{}:{}", self.machine, self.remote_port)
        }
    }
}

/// Pure, process-wide table of port forwards, tracking ownership, port
/// allocation, tab references, grace periods, and disconnect/reconnect transitions.
#[derive(Clone, Debug, Default)]
pub struct PortForwardTable {
    forwards: BTreeMap<String, PortForward>,
    next_seq: u64,
    next_attempt_id: u64,
}

impl PortForwardTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.forwards.is_empty()
    }

    pub fn len(&self) -> usize {
        self.forwards.len()
    }

    pub fn get(&self, id: &str) -> Option<&PortForward> {
        self.forwards.get(id)
    }

    pub fn all(&self) -> impl Iterator<Item = &PortForward> {
        self.forwards.values()
    }

    pub fn for_worktree<'a>(&'a self, worktree: &'a str) -> impl Iterator<Item = &'a PortForward> {
        self.forwards.values().filter(move |f| f.worktree == worktree)
    }

    pub fn for_machine<'a>(&'a self, machine: &'a str) -> impl Iterator<Item = &'a PortForward> {
        self.forwards.values().filter(move |f| f.machine == machine)
    }

    pub fn find(&self, worktree: &str, remote_port: u16) -> Option<&PortForward> {
        self.forwards.values().find(|f| f.worktree == worktree && f.remote_port == remote_port)
    }

    pub fn find_by_local_port(&self, worktree: &str, local_port: u16) -> Option<&PortForward> {
        self.forwards.values().find(|f| f.worktree == worktree && f.local_port == local_port)
    }

    pub fn find_for_tab(&self, tab_id: &str) -> Option<&PortForward> {
        self.forwards.values().find(|f| f.tabs.contains(tab_id))
    }

    /// All local ports currently reserved by any forward across all hosts and worktrees.
    pub fn claimed_local_ports(&self) -> BTreeSet<u16> {
        self.forwards
            .values()
            .filter(|f| !matches!(f.state, ForwardState::Broken { .. }))
            .map(|f| f.local_port)
            .collect()
    }

    /// Confirmed ACTIVE local forwarded endpoints belonging strictly to `worktree`.
    ///
    /// Never includes `Starting`, `Reconnecting`, `HostDisconnected`, or `Broken`
    /// entries (a tentative or stale port could belong to an unrelated Mac service),
    /// and carries exact confirmed address-family bindings (`ipv4`, `ipv6`).
    pub fn allowed_loopback_endpoints_for_worktree(
        &self,
        worktree: &str,
    ) -> Vec<AllowedLoopbackEndpoint> {
        self.forwards
            .values()
            .filter(|f| f.worktree == worktree && matches!(f.state, ForwardState::Active))
            .map(|f| AllowedLoopbackEndpoint::new(f.local_port, true, f.ipv6_bound))
            .collect()
    }

    /// Reserve a new forward entry (or return an existing non-broken one for
    /// the same `(worktree, remote_port)`).
    ///
    /// Returns `Ok((forward_id, reused))`.
    #[allow(clippy::too_many_arguments)]
    pub fn reserve(
        &mut self,
        worktree: &str,
        machine: &str,
        target: &str,
        remote_port: u16,
        started_by: ForwardInitiator,
        manual: bool,
        tab_id: Option<&str>,
        is_port_free: impl FnMut(u16) -> bool,
    ) -> Result<(String, bool), AgentForwardError> {
        if remote_port == 0 {
            return Err(AgentForwardError::InvalidPort { port: remote_port });
        }

        if let Some(existing_id) = self
            .forwards
            .values()
            .find(|f| {
                f.worktree == worktree
                    && f.machine == machine
                    && f.remote_port == remote_port
                    && !matches!(f.state, ForwardState::Broken { .. })
            })
            .map(|f| f.id.clone())
        {
            if let Some(f) = self.forwards.get_mut(&existing_id) {
                if manual {
                    f.manual = true;
                }
                if let Some(tid) = tab_id {
                    f.tabs.insert(tid.to_owned());
                    f.idle_since = None;
                }
            }
            return Ok((existing_id, true));
        }

        // Remove any previously broken entry for the same (worktree, remote_port)
        // before creating a fresh attempt.
        let broken_ids: Vec<String> = self
            .forwards
            .values()
            .filter(|f| {
                f.worktree == worktree
                    && f.machine == machine
                    && f.remote_port == remote_port
                    && matches!(f.state, ForwardState::Broken { .. })
            })
            .map(|f| f.id.clone())
            .collect();
        for id in broken_ids {
            self.forwards.remove(&id);
        }

        let worktree_count = self.forwards.values().filter(|f| f.worktree == worktree).count();
        if worktree_count >= MAX_FORWARDS_PER_WORKTREE {
            return Err(AgentForwardError::LimitReached {
                limit: MAX_FORWARDS_PER_WORKTREE,
                scope: "per worktree",
            });
        }
        if self.forwards.len() >= MAX_TOTAL_FORWARDS {
            return Err(AgentForwardError::LimitReached {
                limit: MAX_TOTAL_FORWARDS,
                scope: "across all hosts",
            });
        }

        let claimed = self.claimed_local_ports();
        let Some(local_port) = choose_local_port(remote_port, &claimed, is_port_free) else {
            return Err(AgentForwardError::LimitReached {
                limit: MAX_TOTAL_FORWARDS,
                scope: "no free local ports",
            });
        };

        self.next_seq = self.next_seq.saturating_add(1);
        self.next_attempt_id = self.next_attempt_id.saturating_add(1);
        let id = format!("pf-{}", self.next_seq);
        let attempt_id = self.next_attempt_id;
        let mut tabs = BTreeSet::new();
        if let Some(tid) = tab_id {
            tabs.insert(tid.to_owned());
        }
        self.forwards.insert(
            id.clone(),
            PortForward {
                id: id.clone(),
                worktree: worktree.to_owned(),
                machine: machine.to_owned(),
                target: target.to_owned(),
                remote_port,
                local_port,
                ipv6_bound: false,
                state: ForwardState::Starting,
                started_by,
                tabs,
                manual,
                idle_since: None,
                runtime_warning: None,
                attempt_id,
            },
        );
        Ok((id, false))
    }

    pub fn update_local_port(&mut self, id: &str, attempt_id: u64, local_port: u16) -> bool {
        if let Some(f) = self.forwards.get_mut(id)
            && f.attempt_id == attempt_id
        {
            f.local_port = local_port;
            return true;
        }
        false
    }

    /// Mark forward `id` active iff `attempt_id` still matches the entry's current
    /// generation. Starts the idle grace timer immediately for non-manual forwards
    /// that do not yet have any attached tab so abandoned openings never leak.
    pub fn mark_active(
        &mut self,
        id: &str,
        attempt_id: u64,
        local_port: u16,
        ipv6_bound: bool,
        now: Instant,
    ) -> bool {
        if let Some(f) = self.forwards.get_mut(id)
            && f.attempt_id == attempt_id
        {
            f.local_port = local_port;
            f.ipv6_bound = ipv6_bound;
            f.state = ForwardState::Active;
            f.runtime_warning = None;
            if !f.manual && f.tabs.is_empty() {
                f.idle_since.get_or_insert(now);
            } else {
                f.idle_since = None;
            }
            return true;
        }
        false
    }

    /// Transition forward `id` to `Reconnecting { attempt }`, bumping its
    /// `attempt_id` and returning the new generation (or `None` if `expected_attempt_id`
    /// is stale).
    pub fn mark_reconnecting(
        &mut self,
        id: &str,
        expected_attempt_id: u64,
        attempt: u32,
    ) -> Option<u64> {
        let f = self.forwards.get_mut(id)?;
        if f.attempt_id != expected_attempt_id {
            return None;
        }
        self.next_attempt_id = self.next_attempt_id.saturating_add(1);
        let next = self.next_attempt_id;
        f.attempt_id = next;
        f.state = ForwardState::Reconnecting { attempt };
        f.runtime_warning = None;
        Some(next)
    }

    /// Mark forward `id` broken iff `expected_attempt_id` still matches.
    pub fn mark_broken(&mut self, id: &str, expected_attempt_id: u64, error: ForwardError) -> bool {
        if let Some(f) = self.forwards.get_mut(id)
            && f.attempt_id == expected_attempt_id
        {
            f.state = ForwardState::Broken { error };
            return true;
        }
        false
    }

    /// Remove any in-flight `Starting` agent-initiated forwards for `machine`
    /// when the per-host "Allow agents to forward ports" switch is turned off,
    /// leaving manual / user-initiated forwards intact.
    pub fn cancel_pending_agent_starts(&mut self, machine: &str) -> Vec<String> {
        let ids: Vec<String> = self
            .forwards
            .values()
            .filter(|f| {
                f.machine == machine
                    && matches!(f.state, ForwardState::Starting)
                    && matches!(f.started_by, ForwardInitiator::Agent { .. })
            })
            .map(|f| f.id.clone())
            .collect();
        for id in &ids {
            self.forwards.remove(id);
        }
        ids
    }

    pub fn set_runtime_warning(&mut self, id: &str, warning: Option<String>) {
        if let Some(f) = self.forwards.get_mut(id) {
            f.runtime_warning = warning;
        }
    }

    /// Attach `tab_id` to forward `id`, detaching `tab_id` from any other
    /// forward it previously used.
    pub fn attach_tab(&mut self, id: &str, tab_id: &str, now: Instant) {
        for (fid, f) in &mut self.forwards {
            if fid == id {
                f.tabs.insert(tab_id.to_owned());
                f.idle_since = None;
            } else if f.tabs.remove(tab_id) && f.tabs.is_empty() && !f.manual {
                f.idle_since.get_or_insert(now);
            }
        }
    }

    /// Detach `tab_id` from every forward (e.g. tab navigated away or closed).
    pub fn detach_tab(&mut self, tab_id: &str, now: Instant) {
        for f in self.forwards.values_mut() {
            if f.tabs.remove(tab_id) && f.tabs.is_empty() && !f.manual {
                f.idle_since.get_or_insert(now);
            }
        }
    }

    /// Prune closed tabs from all forwards, starting the grace timer on any
    /// non-manual forward whose last tab closed.
    pub fn sync_open_tabs(&mut self, open_tabs: &HashSet<String>, now: Instant) {
        for f in self.forwards.values_mut() {
            let had_tabs = !f.tabs.is_empty();
            f.tabs.retain(|tid| open_tabs.contains(tid));
            if had_tabs && f.tabs.is_empty() && !f.manual {
                f.idle_since.get_or_insert(now);
            }
        }
    }

    /// Return IDs of non-manual forwards whose grace period after losing their
    /// last tab has expired.
    pub fn expired_idle_ids(&self, now: Instant, grace: Duration) -> Vec<String> {
        self.forwards
            .values()
            .filter(|f| {
                !f.manual
                    && f.tabs.is_empty()
                    && f.idle_since
                        .is_some_and(|since| now.saturating_duration_since(since) >= grace)
            })
            .map(|f| f.id.clone())
            .collect()
    }

    /// Called when `machine` disconnects in herdr-core.
    ///
    /// Forwards that still have open tabs transition to `HostDisconnected` so
    /// they automatically come back when the host reconnects; tabless forwards
    /// are removed immediately.
    ///
    /// Returns `(kept_disconnected_ids, removed_ids)`.
    pub fn on_host_disconnected(&mut self, machine: &str) -> (Vec<String>, Vec<String>) {
        let mut kept = Vec::new();
        let mut removed = Vec::new();
        let ids: Vec<String> =
            self.forwards.values().filter(|f| f.machine == machine).map(|f| f.id.clone()).collect();
        for id in ids {
            let has_tabs = self.forwards.get(&id).is_some_and(|f| !f.tabs.is_empty());
            if has_tabs {
                if let Some(f) = self.forwards.get_mut(&id) {
                    self.next_attempt_id = self.next_attempt_id.saturating_add(1);
                    f.attempt_id = self.next_attempt_id;
                    f.state = ForwardState::HostDisconnected;
                    f.runtime_warning = None;
                }
                kept.push(id);
            } else {
                self.forwards.remove(&id);
                removed.push(id);
            }
        }
        (kept, removed)
    }

    /// Called when `machine` reconnects in herdr-core with `target`.
    ///
    /// Transitions `HostDisconnected` forwards that still have open tabs back
    /// to `Starting` with a fresh `attempt_id` and returns `(id, attempt_id)`
    /// pairs so the supervisor can respawn them cleanly.
    pub fn on_host_reconnected(&mut self, machine: &str, target: &str) -> Vec<(String, u64)> {
        let mut to_restart = Vec::new();
        for f in self.forwards.values_mut() {
            if f.machine == machine
                && matches!(f.state, ForwardState::HostDisconnected)
                && !f.tabs.is_empty()
            {
                self.next_attempt_id = self.next_attempt_id.saturating_add(1);
                f.attempt_id = self.next_attempt_id;
                f.target = target.to_owned();
                f.state = ForwardState::Starting;
                f.runtime_warning = None;
                to_restart.push((f.id.clone(), f.attempt_id));
            }
        }
        to_restart
    }

    /// Remove and return all forward IDs owned by `worktree` (e.g. on archive).
    pub fn remove_worktree(&mut self, worktree: &str) -> Vec<String> {
        let ids: Vec<String> = self
            .forwards
            .values()
            .filter(|f| f.worktree == worktree)
            .map(|f| f.id.clone())
            .collect();
        for id in &ids {
            self.forwards.remove(id);
        }
        ids
    }

    /// Remove and return all forward IDs belonging to `machine` (e.g. on host
    /// removal or SSH target change).
    pub fn remove_machine(&mut self, machine: &str) -> Vec<String> {
        let ids: Vec<String> =
            self.forwards.values().filter(|f| f.machine == machine).map(|f| f.id.clone()).collect();
        for id in &ids {
            self.forwards.remove(id);
        }
        ids
    }

    pub fn remove(&mut self, id: &str) -> Option<PortForward> {
        self.forwards.remove(id)
    }

    pub fn clear(&mut self) -> Vec<String> {
        let ids: Vec<String> = self.forwards.keys().cloned().collect();
        self.forwards.clear();
        ids
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_rewrites_loopback_urls() {
        let u = parse_loopback_url("http://localhost:3000/app?tab=1#top").unwrap();
        assert_eq!(u.scheme, "http");
        assert_eq!(u.host, LoopbackHost::Localhost);
        assert_eq!(u.port, 3000);
        assert!(u.explicit_port);
        assert_eq!(u.suffix, "/app?tab=1#top");

        assert_eq!(u.rewrite_for_forward(3000, true), "http://localhost:3000/app?tab=1#top");
        assert_eq!(u.rewrite_for_forward(3001, true), "http://localhost:3001/app?tab=1#top");
        assert_eq!(u.rewrite_for_forward(3000, false), "http://127.0.0.1:3000/app?tab=1#top");

        let v4 = parse_loopback_url("http://127.0.0.1:5173").unwrap();
        assert_eq!(v4.port, 5173);
        assert_eq!(v4.rewrite_for_forward(5173, true), "http://127.0.0.1:5173");

        let v6 = parse_loopback_url("https://[::1]:8443/api").unwrap();
        assert_eq!(v6.scheme, "https");
        assert_eq!(v6.port, 8443);
        assert_eq!(v6.rewrite_for_forward(8443, true), "https://[::1]:8443/api");
        assert_eq!(v6.rewrite_for_forward(8443, false), "https://127.0.0.1:8443/api");

        let default_http = parse_loopback_url("http://localhost/health").unwrap();
        assert_eq!(default_http.port, 80);
        assert!(!default_http.explicit_port);
        assert_eq!(default_http.rewrite_for_forward(18080, false), "http://127.0.0.1:18080/health");
    }

    #[test]
    fn rejects_non_loopback_and_malformed_urls() {
        for bad in [
            "",
            "https://example.com:3000",
            "http://192.168.1.10:3000",
            "http://127.0.0.2:3000",
            "http://[::2]:3000",
            "http://user:pass@localhost:3000",
            "http://localhost:0/",
            "http://localhost:99999/",
            "http://localhost\\evil.com:3000/",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "ws://localhost:3000",
            "http://app.localhost:3000",
        ] {
            assert_eq!(parse_loopback_url(bad), None, "should reject {bad:?}");
        }
    }

    #[test]
    fn parses_dialog_port_inputs() {
        assert_eq!(parse_port_input("3000"), Some(3000));
        assert_eq!(parse_port_input(":5173"), Some(5173));
        assert_eq!(parse_port_input("localhost:8080"), Some(8080));
        assert_eq!(parse_port_input("127.0.0.1:4000/foo"), Some(4000));
        assert_eq!(parse_port_input("http://[::1]:9000"), Some(9000));
        assert_eq!(parse_port_input("0"), None);
        assert_eq!(parse_port_input("99999"), None);
        assert_eq!(parse_port_input("example.com:3000"), None);
    }

    #[test]
    fn chooses_same_port_when_free_and_avoids_collisions() {
        let mut claimed = BTreeSet::new();
        assert_eq!(choose_local_port(3000, &claimed, |_| true), Some(3000));

        // Taken on this Mac -> chooses nearby free port 3001.
        assert_eq!(choose_local_port(3000, &claimed, |p| p != 3000), Some(3001));

        // Taken by another host's forward -> chooses 3001.
        claimed.insert(3000);
        assert_eq!(choose_local_port(3000, &claimed, |_| true), Some(3001));

        // Privileged remote port 80 -> never picks a privileged local port.
        let picked = choose_local_port(80, &claimed, |_| true).unwrap();
        assert!(picked >= MIN_UNPRIVILEGED_PORT);
    }

    #[test]
    fn agent_policy_enforces_host_worktree_unprivileged_ports_and_toggle() {
        assert_eq!(
            check_agent_forward_policy("/local/repo", 3000, true),
            Err(AgentForwardError::NotHostWorktree)
        );
        assert_eq!(
            check_agent_forward_policy("ssh://box/home/me/app", 3000, false),
            Err(AgentForwardError::DisabledForHost { host: "box".into() })
        );
        assert_eq!(
            check_agent_forward_policy("ssh://box/home/me/app", 80, true),
            Err(AgentForwardError::PrivilegedPort { port: 80 })
        );
        assert_eq!(
            check_agent_forward_policy("ssh://box/home/me/app", 1023, true),
            Err(AgentForwardError::PrivilegedPort { port: 1023 })
        );
        assert_eq!(
            check_agent_forward_policy("ssh://box/home/me/app", 1024, true),
            Ok("box".into())
        );
        assert_eq!(
            check_agent_forward_policy("ssh://box/home/me/app", 3000, true),
            Ok("box".into())
        );
    }

    #[test]
    fn two_hosts_same_port_never_collide_and_scope_by_worktree() {
        let mut table = PortForwardTable::new();
        let (id_a, reused_a) = table
            .reserve(
                "ssh://box-a/repo",
                "box-a",
                "box-a",
                3000,
                ForwardInitiator::User,
                false,
                Some("tab-1"),
                |_| true,
            )
            .unwrap();
        assert!(!reused_a);
        assert_eq!(table.get(&id_a).unwrap().local_port, 3000);

        let (id_b, reused_b) = table
            .reserve(
                "ssh://box-b/repo",
                "box-b",
                "box-b",
                3000,
                ForwardInitiator::User,
                false,
                Some("tab-2"),
                |_| true,
            )
            .unwrap();
        assert!(!reused_b);
        let port_b = table.get(&id_b).unwrap().local_port;
        assert_ne!(port_b, 3000);
        assert!(port_b >= MIN_UNPRIVILEGED_PORT);

        // Re-requesting for box-a reuses the existing forward.
        let (id_a2, reused_a2) = table
            .reserve(
                "ssh://box-a/repo",
                "box-a",
                "box-a",
                3000,
                ForwardInitiator::Agent { label: "Claude".into() },
                false,
                Some("tab-3"),
                |_| true,
            )
            .unwrap();
        assert!(reused_a2);
        assert_eq!(id_a2, id_a);
        assert_eq!(table.get(&id_a).unwrap().tabs.len(), 2);

        // Starting entries must NOT be granted in the loopback allowlist yet
        // (tentative local port could belong to an unrelated Mac service).
        assert!(table.allowed_loopback_endpoints_for_worktree("ssh://box-a/repo").is_empty());
        assert!(table.allowed_loopback_endpoints_for_worktree("ssh://box-b/repo").is_empty());

        let now = Instant::now();
        let attempt_a = table.get(&id_a).unwrap().attempt_id;
        let attempt_b = table.get(&id_b).unwrap().attempt_id;
        assert!(table.mark_active(&id_a, attempt_a, 3000, true, now));
        assert!(table.mark_active(&id_b, attempt_b, port_b, false, now));

        // Confirmed Active endpoints are strictly isolated per worktree and preserve family.
        assert_eq!(
            table.allowed_loopback_endpoints_for_worktree("ssh://box-a/repo"),
            vec![AllowedLoopbackEndpoint::new(3000, true, true)]
        );
        assert_eq!(
            table.allowed_loopback_endpoints_for_worktree("ssh://box-b/repo"),
            vec![AllowedLoopbackEndpoint::new(port_b, true, false)]
        );

        // Reconnecting immediately revokes the endpoint until the replacement is active.
        let new_attempt_a = table.mark_reconnecting(&id_a, attempt_a, 1).unwrap();
        assert!(table.allowed_loopback_endpoints_for_worktree("ssh://box-a/repo").is_empty());
        // Stale completion from the previous attempt is discarded.
        assert!(!table.mark_broken(
            &id_a,
            attempt_a,
            ForwardError::Other { detail: "stale".into() }
        ));
        assert_eq!(table.get(&id_a).unwrap().state, ForwardState::Reconnecting { attempt: 1 });
        assert!(table.mark_active(&id_a, new_attempt_a, 18099, false, now));
        assert_eq!(
            table.allowed_loopback_endpoints_for_worktree("ssh://box-a/repo"),
            vec![AllowedLoopbackEndpoint::new(18099, true, false)]
        );
    }

    #[test]
    fn grace_period_disconnect_reconnect_and_archive_lifetime() {
        let mut table = PortForwardTable::new();
        let t0 = Instant::now();

        let (tab_fwd, _) = table
            .reserve(
                "ssh://box/app",
                "box",
                "box",
                3000,
                ForwardInitiator::User,
                false,
                Some("tab-1"),
                |_| true,
            )
            .unwrap();
        let (manual_fwd, _) = table
            .reserve(
                "ssh://box/app",
                "box",
                "box",
                4000,
                ForwardInitiator::Agent { label: "Claude".into() },
                true,
                None,
                |_| true,
            )
            .unwrap();
        // Non-manual forward started without a tab yet (e.g. browser_open before tab creation)
        // immediately arms its grace timer on becoming Active so failed tab creation doesn't leak.
        let (unclaimed_fwd, _) = table
            .reserve(
                "ssh://box/app",
                "box",
                "box",
                5000,
                ForwardInitiator::Agent { label: "Claude".into() },
                false,
                None,
                |_| true,
            )
            .unwrap();
        let a_tab = table.get(&tab_fwd).unwrap().attempt_id;
        let a_man = table.get(&manual_fwd).unwrap().attempt_id;
        let a_unc = table.get(&unclaimed_fwd).unwrap().attempt_id;
        assert!(table.mark_active(&tab_fwd, a_tab, 3000, true, t0));
        assert!(table.mark_active(&manual_fwd, a_man, 4000, true, t0));
        assert!(table.mark_active(&unclaimed_fwd, a_unc, 5000, true, t0));
        assert_eq!(
            table.expired_idle_ids(t0 + Duration::from_secs(16), DEFAULT_GRACE_PERIOD),
            vec![unclaimed_fwd.clone()]
        );
        table.remove(&unclaimed_fwd);

        // Detaching tab-1 starts grace period on tab_fwd, not manual_fwd.
        table.detach_tab("tab-1", t0);
        assert!(
            table.expired_idle_ids(t0 + Duration::from_secs(5), DEFAULT_GRACE_PERIOD).is_empty()
        );
        assert_eq!(
            table.expired_idle_ids(t0 + Duration::from_secs(16), DEFAULT_GRACE_PERIOD),
            vec![tab_fwd.clone()]
        );

        // Re-attaching a tab during the grace period cancels expiry.
        table.attach_tab(&tab_fwd, "tab-2", t0 + Duration::from_secs(5));
        assert!(
            table.expired_idle_ids(t0 + Duration::from_secs(30), DEFAULT_GRACE_PERIOD).is_empty()
        );

        // Host disconnect: tab-backed forward stays as HostDisconnected; tabless manual forward is removed.
        let (kept, removed) = table.on_host_disconnected("box");
        assert_eq!(kept, vec![tab_fwd.clone()]);
        assert_eq!(removed, vec![manual_fwd.clone()]);
        assert_eq!(table.get(&tab_fwd).unwrap().state, ForwardState::HostDisconnected);
        assert!(table.get(&manual_fwd).is_none());
        // Stale pre-disconnect attempt cannot mark it broken or active.
        assert!(!table.mark_active(&tab_fwd, a_tab, 3000, true, t0));

        // Host reconnect: tab-backed forward transitions back to Starting with a new attempt_id.
        let restart = table.on_host_reconnected("box", "box-new");
        assert_eq!(restart.len(), 1);
        assert_eq!(restart[0].0, tab_fwd);
        assert_ne!(restart[0].1, a_tab);
        assert_eq!(table.get(&tab_fwd).unwrap().state, ForwardState::Starting);
        assert_eq!(table.get(&tab_fwd).unwrap().target, "box-new");

        // Archiving the worktree removes all remaining forwards.
        let archived = table.remove_worktree("ssh://box/app");
        assert_eq!(archived, vec![tab_fwd]);
        assert!(table.is_empty());

        // Logical remote URL rewriting for persistence preserves path/query/fragment.
        assert_eq!(
            rewrite_to_logical_remote_url("http://127.0.0.1:18050/dash?x=1#top", 3000).as_deref(),
            Some("http://localhost:3000/dash?x=1#top")
        );
    }

    #[test]
    fn cancelling_pending_agent_starts_preserves_user_forwards() {
        let mut table = PortForwardTable::new();
        let (user_id, _) = table
            .reserve(
                "ssh://box/app",
                "box",
                "box",
                3000,
                ForwardInitiator::User,
                true,
                None,
                |_| true,
            )
            .unwrap();
        let (agent_id, _) = table
            .reserve(
                "ssh://box/app",
                "box",
                "box",
                4000,
                ForwardInitiator::Agent { label: "Claude".into() },
                false,
                None,
                |_| true,
            )
            .unwrap();
        let cancelled = table.cancel_pending_agent_starts("box");
        assert_eq!(cancelled, vec![agent_id]);
        assert!(table.get(&user_id).is_some());
    }
}
