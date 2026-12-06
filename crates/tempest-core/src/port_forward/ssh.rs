//! Supervised `ssh -N -L` child process for forwarding a remote SSH host's
//! loopback port (`127.0.0.1:<remote_port>`) to this Mac's loopback
//! (`127.0.0.1:<local_port>`, and `[::1]:<local_port>` when available).
//!
//! Tempest itself never opens a listening TCP socket: `ssh` owns the local
//! listener, bound strictly to loopback with `GatewayPorts=no`,
//! `ExitOnForwardFailure=yes`, and `BatchMode=yes`.

use std::collections::{HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::ForwardError;
use crate::hosts::is_valid_ssh_destination;

const MAX_STDERR_LINES: usize = 64;
const MAX_STDERR_LINE_BYTES: usize = 512;
const STDERR_JOIN_TIMEOUT: Duration = Duration::from_millis(150);
const PROBE_CONFIRM_TIMEOUT: Duration = Duration::from_secs(3);

const PROBE_PENDING: u8 = 0;
const PROBE_CONFIRMED: u8 = 1;
const PROBE_REFUSED: u8 = 2;
const PROBE_PROHIBITED: u8 = 3;

#[derive(Default)]
struct TrackerState {
    closed: bool,
    in_flight_starts: usize,
    pids: HashSet<u32>,
}

/// RAII guard held across the entire `Command::spawn()` -> PID registration
/// RAII barrier held strictly across the `Command::spawn()` -> PID registration
/// critical section so shutdown waits for every spawned child to be accounted
/// for in `pids` before applying bounded termination escalation.
pub struct StartGuard {
    tracker: Arc<TunnelProcessTracker>,
    consumed: bool,
}

impl Drop for StartGuard {
    fn drop(&mut self) {
        if self.consumed {
            return;
        }
        if let Ok(mut guard) = self.tracker.state.lock() {
            guard.in_flight_starts = guard.in_flight_starts.saturating_sub(1);
            self.tracker.changed.notify_all();
        }
    }
}

/// Shared registry of every live `ssh -N -L` child process group spawned by
/// Tempest — including admission control and a spawn-to-registration shutdown
/// barrier — so app quit accounts for every spawned child before signaling.
#[derive(Default)]
pub struct TunnelProcessTracker {
    state: Mutex<TrackerState>,
    changed: Condvar,
}

impl TunnelProcessTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Admit a new spawn-to-registration critical section. Returns `None` once
    /// shutdown has closed admission so no new `ssh` process can spawn after
    /// quit begins.
    pub fn begin_start(self: &Arc<Self>) -> Option<StartGuard> {
        let mut guard = self.state.lock().ok()?;
        if guard.closed {
            return None;
        }
        guard.in_flight_starts = guard.in_flight_starts.saturating_add(1);
        Some(StartGuard { tracker: Arc::clone(self), consumed: false })
    }

    /// Atomically register `pid` and release `start_guard` under the tracker
    /// lock. Returns `true` if shutdown has already closed admission (in which
    /// case `SIGKILL` is sent to `pid`'s process group immediately and the
    /// caller must reap `child` and abort).
    pub fn register_from_guard(&self, pid: u32, mut start_guard: StartGuard) -> bool {
        let was_closed = if let Ok(mut guard) = self.state.lock() {
            guard.pids.insert(pid);
            guard.in_flight_starts = guard.in_flight_starts.saturating_sub(1);
            start_guard.consumed = true;
            let closed = guard.closed;
            self.changed.notify_all();
            closed
        } else {
            false
        };
        if was_closed {
            signal_process_group(pid, true);
        }
        was_closed
    }

    pub fn register(&self, pid: u32) {
        let was_closed = if let Ok(mut guard) = self.state.lock() {
            guard.pids.insert(pid);
            self.changed.notify_all();
            guard.closed
        } else {
            false
        };
        if was_closed {
            signal_process_group(pid, true);
        }
    }

    pub fn unregister(&self, pid: u32) {
        if let Ok(mut guard) = self.state.lock() {
            guard.pids.remove(&pid);
            self.changed.notify_all();
        }
    }

    pub fn active_count(&self) -> usize {
        self.state.lock().map(|g| g.pids.len()).unwrap_or(0)
    }

    pub fn in_flight_starts(&self) -> usize {
        self.state.lock().map(|g| g.in_flight_starts).unwrap_or(0)
    }

    /// Close admission immediately without blocking so no new `ssh` process
    /// can begin spawning once shutdown starts.
    pub fn close_admission(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.closed = true;
            self.changed.notify_all();
        }
    }

    /// Close admission, wait unconditionally on the spawn-to-registration
    /// barrier until every admitted spawn has accounted for its child PID,
    /// then wait up to `timeout` for all tracked children to exit/reap before
    /// sending `SIGKILL` to every remaining tracked process group.
    pub fn close_and_wait(&self, timeout: Duration) {
        if let Ok(mut guard) = self.state.lock() {
            guard.closed = true;
            // Phase 1: shutdown barrier across `Command::spawn()` -> PID registration.
            while guard.in_flight_starts > 0 {
                guard = self.changed.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
            // Phase 2: bounded graceful drain now that every spawned PID is in `pids`.
            let deadline = Instant::now() + timeout;
            while !guard.pids.is_empty() && Instant::now() < deadline {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let (g, _) =
                    self.changed.wait_timeout(guard, remaining).unwrap_or_else(|e| e.into_inner());
                guard = g;
            }
        }
        self.kill_all_now();
    }

    /// Non-blocking emergency termination (`SIGKILL` to each child's process
    /// group + close admission) used as a last-resort `Drop` safety net.
    pub fn kill_all_now(&self) {
        let pids: Vec<u32> = self
            .state
            .lock()
            .map(|mut g| {
                g.closed = true;
                g.pids.iter().copied().collect()
            })
            .unwrap_or_default();
        for pid in pids {
            signal_process_group(pid, true);
        }
    }
}

#[cfg(unix)]
pub(crate) fn signal_process_group(pid: u32, force: bool) {
    let pgid = pid as libc::pid_t;
    if pgid <= 0 {
        return;
    }
    let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
    // SAFETY: `pid` was spawned by us with `process_group(0)`, so `-pgid`
    // addresses strictly that child and its own subprocesses.
    unsafe {
        let _ = libc::kill(-pgid, sig);
        let _ = libc::kill(pgid, sig);
    }
}

#[cfg(not(unix))]
pub(crate) fn signal_process_group(_pid: u32, _force: bool) {}

/// Bounded stderr ring buffer with a monotonic sequence counter so
/// `poll_runtime_error` never stops observing new errors once the ring wraps.
#[derive(Default)]
struct StderrRing {
    entries: VecDeque<(u64, String)>,
    next_seq: u64,
}

impl StderrRing {
    fn push(&mut self, line: String) {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        if self.entries.len() >= MAX_STDERR_LINES {
            self.entries.pop_front();
        }
        self.entries.push_back((seq, line));
    }

    fn take_since(&self, cursor: &mut u64) -> String {
        let mut out = Vec::new();
        for (seq, line) in &self.entries {
            if *seq >= *cursor {
                out.push(line.as_str());
            }
        }
        *cursor = self.next_seq;
        out.join("\n")
    }

    fn snapshot(&self) -> String {
        self.entries.iter().map(|(_, s)| s.as_str()).collect::<Vec<_>>().join("\n")
    }
}

/// Configuration for spawning one `ssh -N -L` tunnel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshForwardConfig {
    /// Path to `ssh` binary (defaults to `"ssh"`).
    pub ssh_binary: PathBuf,
    /// Exact SSH destination (`Machine.target`), e.g. `"vps"`, `"me@10.0.0.7:2222"`,
    /// or `"ssh://me@host:2222"`.
    pub target: String,
    /// Local loopback port on this Mac (`>= 1024`).
    pub local_port: u16,
    /// Remote loopback port on the SSH host (`127.0.0.1:<remote_port>`).
    pub remote_port: u16,
    /// Also bind `[::1]:<local_port>` alongside `127.0.0.1:<local_port>`.
    pub bind_ipv6: bool,
    /// Extra `ssh` arguments placed before `--` (used by tests to pass `-F`
    /// without touching the user's `~/.ssh/config`).
    pub extra_args: Vec<String>,
}

impl SshForwardConfig {
    pub fn new(target: impl Into<String>, local_port: u16, remote_port: u16) -> Self {
        Self {
            ssh_binary: PathBuf::from("ssh"),
            target: target.into(),
            local_port,
            remote_port,
            bind_ipv6: true,
            extra_args: Vec::new(),
        }
    }
}

/// Split an SSH destination as herdr-core stores it (`vps`, `me@10.0.0.7:2222`,
/// `[::1]:2222`, `ssh://me@host:2222`) into `(optional_port, destination_arg)`.
pub fn parse_ssh_destination(
    host_label: &str,
    target: &str,
) -> Result<(Option<u16>, String), ForwardError> {
    let trimmed = target.trim();
    if !is_valid_ssh_destination(trimmed) {
        return Err(ForwardError::InvalidDestination {
            host: host_label.to_owned(),
            detail: format!("refusing unsafe SSH destination {trimmed:?}"),
        });
    }
    if trimmed.starts_with("ssh://") {
        return Ok((None, trimmed.to_owned()));
    }
    // `[ipv6]:port` or `user@[ipv6]:port`
    if let Some((prefix, rest)) = trimmed.split_once('[')
        && let Some((addr, after_bracket)) = rest.split_once(']')
    {
        if let Some(port_raw) = after_bracket.strip_prefix(':') {
            let port: u16 = port_raw.parse().ok().filter(|&p| p > 0).ok_or_else(|| {
                ForwardError::InvalidDestination {
                    host: host_label.to_owned(),
                    detail: format!("invalid port in destination {trimmed:?}"),
                }
            })?;
            return Ok((Some(port), format!("{prefix}{addr}")));
        }
        if after_bracket.is_empty() {
            return Ok((None, format!("{prefix}{addr}")));
        }
        return Err(ForwardError::InvalidDestination {
            host: host_label.to_owned(),
            detail: format!("malformed bracketed destination {trimmed:?}"),
        });
    }
    // `[user@]host:port` (exactly one colon so raw IPv6 literals are left untouched)
    let (user_prefix, host_part) = match trimmed.rsplit_once('@') {
        Some((user, host)) => (Some(user), host),
        None => (None, trimmed),
    };
    if let Some((host, port_raw)) = host_part.split_once(':')
        && !host.is_empty()
        && !port_raw.contains(':')
        && port_raw.bytes().all(|b| b.is_ascii_digit())
    {
        let port: u16 = port_raw.parse().ok().filter(|&p| p > 0).ok_or_else(|| {
            ForwardError::InvalidDestination {
                host: host_label.to_owned(),
                detail: format!("invalid port in destination {trimmed:?}"),
            }
        })?;
        let dest = match user_prefix {
            Some(user) => format!("{user}@{host}"),
            None => host.to_owned(),
        };
        return Ok((Some(port), dest));
    }
    Ok((None, trimmed.to_owned()))
}

/// Build the exact argument vector for `ssh -N -L ...`.
pub fn build_ssh_args(
    host_label: &str,
    config: &SshForwardConfig,
) -> Result<Vec<String>, ForwardError> {
    if config.local_port == 0 || config.remote_port == 0 {
        return Err(ForwardError::InvalidDestination {
            host: host_label.to_owned(),
            detail: "port must be 1..=65535".to_owned(),
        });
    }
    let (explicit_port, destination) = parse_ssh_destination(host_label, &config.target)?;
    let mut args = vec![
        "-N".to_owned(),
        "-T".to_owned(),
        "-o".to_owned(),
        "BatchMode=yes".to_owned(),
        "-o".to_owned(),
        "ExitOnForwardFailure=yes".to_owned(),
        "-o".to_owned(),
        "GatewayPorts=no".to_owned(),
        "-o".to_owned(),
        "ServerAliveInterval=15".to_owned(),
        "-o".to_owned(),
        "ServerAliveCountMax=3".to_owned(),
        "-o".to_owned(),
        "ConnectTimeout=10".to_owned(),
        "-o".to_owned(),
        "ControlMaster=no".to_owned(),
        "-o".to_owned(),
        "ControlPath=none".to_owned(),
        "-o".to_owned(),
        "ControlPersist=no".to_owned(),
        "-o".to_owned(),
        "ForkAfterAuthentication=no".to_owned(),
        "-o".to_owned(),
        "LogLevel=DEBUG2".to_owned(),
        "-L".to_owned(),
        format!("127.0.0.1:{}:127.0.0.1:{}", config.local_port, config.remote_port),
    ];
    if config.bind_ipv6 {
        args.push("-L".to_owned());
        args.push(format!("[::1]:{}:127.0.0.1:{}", config.local_port, config.remote_port));
    }
    if let Some(port) = explicit_port {
        args.push("-p".to_owned());
        args.push(port.to_string());
    }
    args.extend(config.extra_args.iter().cloned());
    args.push("--".to_owned());
    args.push(destination);
    Ok(args)
}

/// True if stderr indicates `[::1]` could not be bound because IPv6 loopback is
/// unavailable on this machine (rather than the port already being in use).
pub fn is_ipv6_unavailable_stderr(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    let mentions_v6 = lower.contains("::1") || lower.contains("ipv6");
    mentions_v6
        && (lower.contains("cannot assign requested address")
            || lower.contains("address family not supported")
            || lower.contains("protocol not supported")
            || lower.contains("no route to host"))
}

/// Classify `ssh` stderr into a user-facing [`ForwardError`].
pub fn classify_ssh_stderr(
    host: &str,
    local_port: u16,
    remote_port: u16,
    stderr: &str,
) -> ForwardError {
    let summary = summarize_stderr(stderr);
    let lower = stderr.to_ascii_lowercase();

    if lower.contains("administratively prohibited") {
        return ForwardError::HostForwardingDisabled { host: host.to_owned(), detail: summary };
    }
    if lower.contains("open failed: connect failed")
        || (lower.contains("channel") && lower.contains("connect failed: connection refused"))
    {
        return ForwardError::NothingListening { host: host.to_owned(), remote_port };
    }
    if lower.contains("address already in use")
        || lower.contains("cannot listen to port")
        || lower.contains("could not request local forwarding")
    {
        return ForwardError::LocalPortTaken { local_port, detail: summary };
    }
    if lower.contains("permission denied")
        || lower.contains("host key verification failed")
        || lower.contains("authentication failed")
        || lower.contains("passphrase")
        || lower.contains("keyboard-interactive")
        || lower.contains("no more authentication methods")
        || lower.contains("too many authentication failures")
    {
        return ForwardError::AuthRequired { host: host.to_owned(), detail: summary };
    }
    if lower.contains("could not resolve hostname")
        || lower.contains("nodename nor servname")
        || lower.contains("name or service not known")
        || lower.contains("connection refused")
        || lower.contains("connection timed out")
        || lower.contains("operation timed out")
        || lower.contains("no route to host")
        || lower.contains("network is unreachable")
        || lower.contains("connection reset")
        || lower.contains("broken pipe")
        || lower.contains("kex_exchange_identification")
        || lower.contains("connection closed by")
        || lower.contains("client_loop: send disconnect")
    {
        return ForwardError::HostUnreachable { host: host.to_owned(), detail: summary };
    }
    ForwardError::Other {
        detail: if summary.is_empty() {
            format!("ssh exited unexpectedly for {host}")
        } else {
            summary
        },
    }
}

pub(crate) fn summarize_stderr(stderr: &str) -> String {
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !line.starts_with("Warning: Permanently added")
                && !line.starts_with("debug1:")
                && !line.starts_with("debug2:")
                && !line.starts_with("debug3:")
        })
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    // Prefer the most informative error line (last non-empty line, or joined last 2).
    let take_from = lines.len().saturating_sub(2);
    let joined = lines[take_from..].join("; ");
    joined.chars().take(240).collect()
}

/// Live supervised `ssh -N -L` child process. Dropping it immediately stops
/// and reaps the child so no orphan `ssh` process is left behind.
pub struct SshTunnel {
    child: Child,
    pid: u32,
    tracker: Option<Arc<TunnelProcessTracker>>,
    stderr_ring: Arc<Mutex<StderrRing>>,
    stderr_cursor: u64,
    stderr_done: Arc<(Mutex<bool>, Condvar)>,
    pub local_port: u16,
    pub ipv6_bound: bool,
}

impl SshTunnel {
    /// Start an `ssh -N -L` tunnel, automatically falling back to IPv4-only if
    /// `[::1]` loopback is unavailable on this host.
    pub fn start_with_fallback(
        host: &str,
        config: &SshForwardConfig,
        startup_timeout: Duration,
    ) -> Result<Self, ForwardError> {
        Self::start_with_fallback_cancellable(
            host,
            config,
            startup_timeout,
            Arc::new(AtomicBool::new(false)),
            None,
        )
    }

    /// Cancellable variant of [`Self::start_with_fallback`] that registers the
    /// spawned child immediately in `tracker` and aborts cleanly if `cancel`
    /// flips to `true` before readiness.
    pub fn start_with_fallback_cancellable(
        host: &str,
        config: &SshForwardConfig,
        startup_timeout: Duration,
        cancel: Arc<AtomicBool>,
        tracker: Option<Arc<TunnelProcessTracker>>,
    ) -> Result<Self, ForwardError> {
        match Self::start_cancellable(
            host,
            config,
            startup_timeout,
            Arc::clone(&cancel),
            tracker.clone(),
        ) {
            Ok(tunnel) => Ok(tunnel),
            Err(err)
                if !cancel.load(Ordering::Acquire)
                    && config.bind_ipv6
                    && is_ipv6_unavailable_stderr(&err.to_string()) =>
            {
                let mut v4_only = config.clone();
                v4_only.bind_ipv6 = false;
                Self::start_cancellable(host, &v4_only, startup_timeout, cancel, tracker)
            }
            Err(err) => Err(err),
        }
    }

    /// Spawn `ssh -N -L`, wait until the local forwarded port accepts a
    /// connection, and verify the remote host port is actually listening.
    pub fn start(
        host: &str,
        config: &SshForwardConfig,
        startup_timeout: Duration,
    ) -> Result<Self, ForwardError> {
        Self::start_cancellable(
            host,
            config,
            startup_timeout,
            Arc::new(AtomicBool::new(false)),
            None,
        )
    }

    /// Cancellable variant of [`Self::start`].
    pub fn start_cancellable(
        host: &str,
        config: &SshForwardConfig,
        startup_timeout: Duration,
        cancel: Arc<AtomicBool>,
        tracker: Option<Arc<TunnelProcessTracker>>,
    ) -> Result<Self, ForwardError> {
        // Hold the spawn-to-registration barrier strictly across `Command::spawn()`
        // -> `register_from_guard(pid)` so quit waits for every spawned child to
        // be registered before applying bounded termination escalation.
        let start_guard = match &tracker {
            Some(t) => Some(t.begin_start().ok_or(ForwardError::Cancelled)?),
            None => None,
        };
        if cancel.load(Ordering::Acquire) {
            return Err(ForwardError::Cancelled);
        }
        let args = build_ssh_args(host, config)?;
        let mut cmd = Command::new(&config.ssh_binary);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .env("SSH_ASKPASS_REQUIRE", "never")
            .env_remove("SSH_ASKPASS")
            .env_remove("DISPLAY");
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            cmd.process_group(0);
            crate::process::keep_only_standard_descriptors(&mut cmd);
        }

        let mut child = cmd.spawn().map_err(|err| ForwardError::Other {
            detail: format!("could not run {}: {err}", config.ssh_binary.display()),
        })?;
        let pid = child.id();
        if let (Some(t), Some(guard)) = (&tracker, start_guard)
            && t.register_from_guard(pid, guard)
        {
            // Shutdown already closed admission while we were mid-spawn:
            // `register_from_guard` has signaled SIGKILL; reap immediately.
            let _ = child.wait();
            t.unregister(pid);
            return Err(ForwardError::Cancelled);
        }

        let stderr_ring = Arc::new(Mutex::new(StderrRing::default()));
        let stderr_done = Arc::new((Mutex::new(false), Condvar::new()));
        let v4_bound = Arc::new(AtomicBool::new(false));
        let v6_bound = Arc::new(AtomicBool::new(false));
        let session_ready = Arc::new(AtomicBool::new(false));
        let probe_outcome = Arc::new(AtomicU8::new(PROBE_PENDING));
        let expected_v4_marker =
            format!("Local forwarding listening on 127.0.0.1 port {}.", config.local_port);
        let expected_v6_marker =
            format!("Local forwarding listening on ::1 port {}.", config.local_port);

        if let Some(stderr) = child.stderr.take() {
            let sink = Arc::clone(&stderr_ring);
            let done_pair = Arc::clone(&stderr_done);
            let v4_flag = Arc::clone(&v4_bound);
            let v6_flag = Arc::clone(&v6_bound);
            let ready_flag = Arc::clone(&session_ready);
            let outcome_flag = Arc::clone(&probe_outcome);
            let spawned =
                thread::Builder::new().name("tempest-ssh-fwd-stderr".into()).spawn(move || {
                    let reader = BufReader::new(stderr);
                    for line in reader.lines().map_while(Result::ok) {
                        if line.contains(&expected_v4_marker) {
                            v4_flag.store(true, Ordering::Release);
                        }
                        if line.contains(&expected_v6_marker) {
                            v6_flag.store(true, Ordering::Release);
                        }
                        if line.contains("Entering interactive session.") {
                            ready_flag.store(true, Ordering::Release);
                        }
                        let lower = line.to_ascii_lowercase();
                        if lower.contains("open confirm") {
                            let _ = outcome_flag.compare_exchange(
                                PROBE_PENDING,
                                PROBE_CONFIRMED,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            );
                        } else if lower.contains("administratively prohibited") {
                            outcome_flag.store(PROBE_PROHIBITED, Ordering::Release);
                        } else if lower.contains("open failed: connect failed")
                            || (lower.contains("open failed")
                                && lower.contains("connection refused"))
                            || (lower.contains("channel") && lower.contains("open failed"))
                        {
                            let _ = outcome_flag.compare_exchange(
                                PROBE_PENDING,
                                PROBE_REFUSED,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            );
                        }

                        let trimmed = line.trim();
                        let is_debug = trimmed.starts_with("debug1:")
                            || trimmed.starts_with("debug2:")
                            || trimmed.starts_with("debug3:");
                        let keep = !is_debug
                            || lower.contains("cannot listen")
                            || lower.contains("address already in use")
                            || lower.contains("cannot assign")
                            || lower.contains("open failed")
                            || lower.contains("administratively prohibited");
                        if keep {
                            let truncated: String =
                                line.chars().take(MAX_STDERR_LINE_BYTES).collect();
                            if let Ok(mut guard) = sink.lock() {
                                guard.push(truncated);
                            }
                        }
                    }
                    let (lock, cvar) = &*done_pair;
                    if let Ok(mut done) = lock.lock() {
                        *done = true;
                        cvar.notify_all();
                    }
                });
            if spawned.is_err() {
                let (lock, cvar) = &*stderr_done;
                if let Ok(mut done) = lock.lock() {
                    *done = true;
                    cvar.notify_all();
                }
            }
        } else {
            let (lock, cvar) = &*stderr_done;
            if let Ok(mut done) = lock.lock() {
                *done = true;
                cvar.notify_all();
            }
        }

        let mut tunnel = Self {
            child,
            pid,
            tracker,
            stderr_ring,
            stderr_cursor: 0,
            stderr_done,
            local_port: config.local_port,
            ipv6_bound: false,
        };

        // Re-check cancellation immediately after spawning so a quit race
        // between the pre-spawn check and `spawn()` never leaves a child behind.
        if cancel.load(Ordering::Acquire) {
            tunnel.stop();
            return Err(ForwardError::Cancelled);
        }

        let deadline = Instant::now() + startup_timeout;
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, config.local_port));

        loop {
            if cancel.load(Ordering::Acquire) {
                tunnel.stop();
                return Err(ForwardError::Cancelled);
            }

            if let Ok(Some(_)) = tunnel.child.try_wait() {
                tunnel.wait_stderr_bounded();
                tunnel.unregister_pid();
                let stderr = tunnel.stderr_snapshot();
                if config.bind_ipv6 && is_ipv6_unavailable_stderr(&stderr) {
                    return Err(ForwardError::Other { detail: stderr });
                }
                return Err(classify_ssh_stderr(
                    host,
                    config.local_port,
                    config.remote_port,
                    &stderr,
                ));
            }

            // Wait until OUR ssh child confirms it bound `127.0.0.1:<local_port>`
            // (and `[::1]` when requested) and entered its forwarding session.
            let v4_ok = v4_bound.load(Ordering::Acquire);
            let v6_ok = !config.bind_ipv6 || v6_bound.load(Ordering::Acquire);
            if v4_ok
                && v6_ok
                && session_ready.load(Ordering::Acquire)
                && let Ok(mut stream) =
                    TcpStream::connect_timeout(&addr, Duration::from_millis(250))
            {
                // Keep the probe stream open until OpenSSH reports an
                // affirmative `open confirm` or an `open failed` /
                // `administratively prohibited` channel decision on stderr.
                let _ = stream.set_nonblocking(true);
                let probe_deadline = deadline.min(Instant::now() + PROBE_CONFIRM_TIMEOUT);
                let mut byte = [0u8; 1];
                let mut got_eof = false;
                loop {
                    if cancel.load(Ordering::Acquire) {
                        drop(stream);
                        tunnel.stop();
                        return Err(ForwardError::Cancelled);
                    }
                    match probe_outcome.load(Ordering::Acquire) {
                        PROBE_CONFIRMED => {
                            drop(stream);
                            tunnel.ipv6_bound = v6_bound.load(Ordering::Acquire);
                            tunnel.stderr_cursor = tunnel.stderr_seq();
                            return Ok(tunnel);
                        }
                        PROBE_PROHIBITED => {
                            drop(stream);
                            thread::sleep(Duration::from_millis(20));
                            let stderr = tunnel.stderr_snapshot();
                            tunnel.stop();
                            return Err(ForwardError::HostForwardingDisabled {
                                host: host.to_owned(),
                                detail: summarize_stderr(&stderr),
                            });
                        }
                        PROBE_REFUSED => {
                            drop(stream);
                            tunnel.stop();
                            return Err(ForwardError::NothingListening {
                                host: host.to_owned(),
                                remote_port: config.remote_port,
                            });
                        }
                        _ => {}
                    }
                    match stream.read(&mut byte) {
                        Ok(0) => {
                            got_eof = true;
                            // Give ssh a brief window to flush its `open failed` stderr line.
                            let flush_until = Instant::now() + Duration::from_millis(120);
                            while Instant::now() < flush_until {
                                match probe_outcome.load(Ordering::Acquire) {
                                    PROBE_PROHIBITED => {
                                        drop(stream);
                                        let stderr = tunnel.stderr_snapshot();
                                        tunnel.stop();
                                        return Err(ForwardError::HostForwardingDisabled {
                                            host: host.to_owned(),
                                            detail: summarize_stderr(&stderr),
                                        });
                                    }
                                    PROBE_REFUSED => {
                                        drop(stream);
                                        tunnel.stop();
                                        return Err(ForwardError::NothingListening {
                                            host: host.to_owned(),
                                            remote_port: config.remote_port,
                                        });
                                    }
                                    PROBE_CONFIRMED => {
                                        drop(stream);
                                        tunnel.ipv6_bound = v6_bound.load(Ordering::Acquire);
                                        tunnel.stderr_cursor = tunnel.stderr_seq();
                                        return Ok(tunnel);
                                    }
                                    _ => thread::sleep(Duration::from_millis(10)),
                                }
                            }
                            if probe_outcome.load(Ordering::Acquire) == PROBE_CONFIRMED {
                                drop(stream);
                                tunnel.ipv6_bound = v6_bound.load(Ordering::Acquire);
                                tunnel.stderr_cursor = tunnel.stderr_seq();
                                return Ok(tunnel);
                            }
                            break;
                        }
                        Ok(_) => {
                            // Remote server sent banner bytes immediately — definitely listening.
                            drop(stream);
                            tunnel.ipv6_bound = v6_bound.load(Ordering::Acquire);
                            tunnel.stderr_cursor = tunnel.stderr_seq();
                            return Ok(tunnel);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(_) => break,
                    }
                    if let Ok(Some(_)) = tunnel.child.try_wait() {
                        drop(stream);
                        tunnel.wait_stderr_bounded();
                        tunnel.unregister_pid();
                        let stderr = tunnel.stderr_snapshot();
                        return Err(classify_ssh_stderr(
                            host,
                            config.local_port,
                            config.remote_port,
                            &stderr,
                        ));
                    }
                    if Instant::now() >= probe_deadline {
                        break;
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                drop(stream);
                if probe_outcome.load(Ordering::Acquire) == PROBE_CONFIRMED {
                    tunnel.ipv6_bound = v6_bound.load(Ordering::Acquire);
                    tunnel.stderr_cursor = tunnel.stderr_seq();
                    return Ok(tunnel);
                }
                let stderr = tunnel.stderr_snapshot();
                let lower = stderr.to_ascii_lowercase();
                if lower.contains("administratively prohibited") {
                    tunnel.stop();
                    return Err(ForwardError::HostForwardingDisabled {
                        host: host.to_owned(),
                        detail: summarize_stderr(&stderr),
                    });
                }
                if lower.contains("open confirm")
                    && !lower.contains("open failed")
                    && !lower.contains("connect failed")
                {
                    tunnel.ipv6_bound = v6_bound.load(Ordering::Acquire);
                    tunnel.stderr_cursor = tunnel.stderr_seq();
                    return Ok(tunnel);
                }
                if lower.contains("open failed") || lower.contains("connect failed") || got_eof {
                    tunnel.stop();
                    return Err(ForwardError::NothingListening {
                        host: host.to_owned(),
                        remote_port: config.remote_port,
                    });
                }
                // Never treat an unconfirmed reset or timeout as Active.
                tunnel.stop();
                return Err(ForwardError::HostUnreachable {
                    host: host.to_owned(),
                    detail: format!(
                        "remote port {} did not confirm channel open within {}s",
                        config.remote_port,
                        PROBE_CONFIRM_TIMEOUT.as_secs()
                    ),
                });
            }

            if Instant::now() >= deadline {
                tunnel.stop();
                let stderr = tunnel.stderr_snapshot();
                let classified =
                    classify_ssh_stderr(host, config.local_port, config.remote_port, &stderr);
                return Err(match classified {
                    ForwardError::Other { .. } if stderr.trim().is_empty() => {
                        ForwardError::HostUnreachable {
                            host: host.to_owned(),
                            detail: format!(
                                "timed out waiting for SSH forward to port {}",
                                config.remote_port
                            ),
                        }
                    }
                    other => other,
                });
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    /// Non-blocking check whether the supervised `ssh` child has exited.
    pub fn try_poll_exit(&mut self, host: &str, remote_port: u16) -> Option<ForwardError> {
        match self.child.try_wait() {
            Ok(Some(_)) => {
                self.wait_stderr_bounded();
                self.unregister_pid();
                let stderr = self.stderr_snapshot();
                Some(classify_ssh_stderr(host, self.local_port, remote_port, &stderr))
            }
            Ok(None) => None,
            Err(err) => Some(ForwardError::Other { detail: format!("failed checking ssh: {err}") }),
        }
    }

    /// Inspect new stderr lines emitted while running (e.g. if the remote dev
    /// server stopped listening after the tunnel came up). Uses a monotonic
    /// sequence cursor so errors are never lost after the 64-line ring wraps.
    pub fn poll_runtime_error(&mut self, host: &str, remote_port: u16) -> Option<ForwardError> {
        let new_lines = {
            let guard = self.stderr_ring.lock().ok()?;
            let text = guard.take_since(&mut self.stderr_cursor);
            if text.is_empty() {
                return None;
            }
            text
        };
        classify_runtime_stderr(host, remote_port, &new_lines)
    }

    /// Cleanly terminate and reap the `ssh` child process group with bounded
    /// waits so teardown can never hang indefinitely.
    pub fn stop(&mut self) {
        if let Ok(Some(_)) = self.child.try_wait() {
            self.unregister_pid();
            self.wait_stderr_bounded();
            return;
        }
        signal_process_group(self.pid, false);
        let deadline = Instant::now() + Duration::from_millis(350);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                self.unregister_pid();
                self.wait_stderr_bounded();
                return;
            }
            thread::sleep(Duration::from_millis(15));
        }
        signal_process_group(self.pid, true);
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.unregister_pid();
        self.wait_stderr_bounded();
    }

    fn unregister_pid(&self) {
        if let Some(t) = &self.tracker {
            t.unregister(self.pid);
        }
    }

    fn stderr_seq(&self) -> u64 {
        self.stderr_ring.lock().map(|g| g.next_seq).unwrap_or(0)
    }

    fn stderr_snapshot(&self) -> String {
        self.stderr_ring.lock().map(|g| g.snapshot()).unwrap_or_default()
    }

    fn wait_stderr_bounded(&self) {
        let (lock, cvar) = &*self.stderr_done;
        if let Ok(guard) = lock.lock()
            && !*guard
        {
            let _ = cvar.wait_timeout_while(guard, STDERR_JOIN_TIMEOUT, |done| !*done);
        }
    }
}

fn classify_runtime_stderr(host: &str, remote_port: u16, new_lines: &str) -> Option<ForwardError> {
    let lower = new_lines.to_ascii_lowercase();
    if lower.contains("administratively prohibited") {
        return Some(ForwardError::HostForwardingDisabled {
            host: host.to_owned(),
            detail: summarize_stderr(new_lines),
        });
    }
    if lower.contains("open failed: connect failed")
        || (lower.contains("channel") && lower.contains("connect failed"))
    {
        return Some(ForwardError::NothingListening { host: host.to_owned(), remote_port });
    }
    None
}

impl Drop for SshTunnel {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_safe_loopback_only_ssh_args() {
        let cfg = SshForwardConfig::new("devbox", 3000, 3000);
        let args = build_ssh_args("devbox", &cfg).unwrap();
        assert!(args.contains(&"-N".to_owned()));
        assert!(args.contains(&"-T".to_owned()));
        assert!(args.contains(&"BatchMode=yes".to_owned()));
        assert!(args.contains(&"ExitOnForwardFailure=yes".to_owned()));
        assert!(args.contains(&"GatewayPorts=no".to_owned()));
        assert!(args.contains(&"ControlMaster=no".to_owned()));
        assert!(args.contains(&"ControlPath=none".to_owned()));
        assert!(args.contains(&"ControlPersist=no".to_owned()));
        assert!(args.contains(&"127.0.0.1:3000:127.0.0.1:3000".to_owned()));
        assert!(args.contains(&"[::1]:3000:127.0.0.1:3000".to_owned()));
        assert_eq!(args[args.len() - 2], "--");
        assert_eq!(args[args.len() - 1], "devbox");
    }

    #[test]
    fn splits_explicit_ports_and_rejects_unsafe_destinations() {
        assert_eq!(
            parse_ssh_destination("box", "me@10.0.0.7:2222").unwrap(),
            (Some(2222), "me@10.0.0.7".into())
        );
        assert_eq!(parse_ssh_destination("box", "[::1]:2222").unwrap(), (Some(2222), "::1".into()));
        assert_eq!(
            parse_ssh_destination("box", "ssh://me@host:2222").unwrap(),
            (None, "ssh://me@host:2222".into())
        );
        assert_eq!(parse_ssh_destination("box", "my-alias").unwrap(), (None, "my-alias".into()));
        assert!(parse_ssh_destination("box", "-oProxyCommand=id").is_err());
        assert!(parse_ssh_destination("box", "host name").is_err());
        assert!(parse_ssh_destination("box", "host\nid").is_err());
    }

    #[test]
    fn classifies_ssh_stderr_errors_accurately() {
        assert!(matches!(
            classify_ssh_stderr("box", 3000, 3000, "Permission denied (publickey,password)."),
            ForwardError::AuthRequired { .. }
        ));
        assert!(matches!(
            classify_ssh_stderr("box", 3000, 3000, "Host key verification failed."),
            ForwardError::AuthRequired { .. }
        ));
        assert!(matches!(
            classify_ssh_stderr(
                "box",
                3000,
                3000,
                "bind [127.0.0.1]:3000: Address already in use\nchannel_setup_fwd_listener_tcpip: cannot listen to port: 3000\nCould not request local forwarding."
            ),
            ForwardError::LocalPortTaken { local_port: 3000, .. }
        ));
        assert!(matches!(
            classify_ssh_stderr(
                "box",
                3000,
                3000,
                "channel 2: open failed: connect failed: Connection refused"
            ),
            ForwardError::NothingListening { remote_port: 3000, .. }
        ));
        assert!(matches!(
            classify_ssh_stderr(
                "box",
                3000,
                3000,
                "channel 2: open failed: administratively prohibited: open failed"
            ),
            ForwardError::HostForwardingDisabled { .. }
        ));
        assert!(matches!(
            classify_ssh_stderr(
                "box",
                3000,
                3000,
                "ssh: Could not resolve hostname box: nodename nor servname provided"
            ),
            ForwardError::HostUnreachable { .. }
        ));
    }

    #[test]
    fn stderr_ring_detects_runtime_errors_after_wrap() {
        let mut ring = StderrRing::default();
        let mut cursor = 0u64;
        // Fill past MAX_STDERR_LINES (64) to wrap the ring buffer.
        for i in 0..(MAX_STDERR_LINES + 25) {
            ring.push(format!("unrelated warning {i}"));
        }
        let initial = ring.take_since(&mut cursor);
        assert!(classify_runtime_stderr("box", 3000, &initial).is_none());

        // Subsequent failure after the ring has wrapped MUST still be observed.
        ring.push("channel 9: open failed: connect failed: Connection refused".to_owned());
        let after = ring.take_since(&mut cursor);
        assert!(matches!(
            classify_runtime_stderr("box", 3000, &after),
            Some(ForwardError::NothingListening { remote_port: 3000, .. })
        ));
        // Second read with no new lines returns empty.
        assert!(ring.take_since(&mut cursor).is_empty());
    }
}
