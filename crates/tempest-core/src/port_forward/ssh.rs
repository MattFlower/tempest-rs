//! Supervised `ssh -N -L` child process for forwarding a remote SSH host's
//! loopback port (`127.0.0.1:<remote_port>`) to this Mac's loopback
//! (`127.0.0.1:<local_port>`, and `[::1]:<local_port>` when available).
//!
//! Tempest itself never opens a listening TCP socket: `ssh` owns the local
//! listener, bound strictly to loopback with `GatewayPorts=no`,
//! `ExitOnForwardFailure=yes`, and `BatchMode=yes`.

use std::io::{BufRead, BufReader, Read};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::ForwardError;
use crate::hosts::is_valid_ssh_destination;

const MAX_STDERR_LINES: usize = 64;
const MAX_STDERR_LINE_BYTES: usize = 512;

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
        "LogLevel=DEBUG1".to_owned(),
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

fn summarize_stderr(stderr: &str) -> String {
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
    stderr_lines: Arc<Mutex<Vec<String>>>,
    stderr_cursor: usize,
    stderr_thread: Option<JoinHandle<()>>,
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
        match Self::start(host, config, startup_timeout) {
            Ok(tunnel) => Ok(tunnel),
            Err(err) if config.bind_ipv6 && is_ipv6_unavailable_stderr(&err.to_string()) => {
                let mut v4_only = config.clone();
                v4_only.bind_ipv6 = false;
                Self::start(host, &v4_only, startup_timeout)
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
        let args = build_ssh_args(host, config)?;
        let mut cmd = Command::new(&config.ssh_binary);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .env("SSH_ASKPASS_REQUIRE", "never")
            .env_remove("SSH_ASKPASS")
            .env_remove("DISPLAY");

        let mut child = cmd.spawn().map_err(|err| ForwardError::Other {
            detail: format!("could not run {}: {err}", config.ssh_binary.display()),
        })?;

        let stderr_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let local_bound = Arc::new(AtomicBool::new(false));
        let session_ready = Arc::new(AtomicBool::new(false));
        let expected_bind_marker =
            format!("Local forwarding listening on 127.0.0.1 port {}.", config.local_port);
        let stderr_thread = child.stderr.take().and_then(|stderr| {
            let sink = Arc::clone(&stderr_lines);
            let bound_flag = Arc::clone(&local_bound);
            let ready_flag = Arc::clone(&session_ready);
            thread::Builder::new()
                .name("tempest-ssh-fwd-stderr".into())
                .spawn(move || {
                    let reader = BufReader::new(stderr);
                    for line in reader.lines().map_while(Result::ok) {
                        if line.contains(&expected_bind_marker) {
                            bound_flag.store(true, Ordering::Release);
                        }
                        if line.contains("Entering interactive session.") {
                            ready_flag.store(true, Ordering::Release);
                        }
                        let trimmed = line.trim();
                        // Keep error/warning lines in the bounded stderr ring; skip noisy
                        // debug1 trace lines unless they mention forwarding/bind errors.
                        let keep = !trimmed.starts_with("debug1:")
                            || trimmed.to_ascii_lowercase().contains("forward")
                            || trimmed.to_ascii_lowercase().contains("cannot listen")
                            || trimmed.to_ascii_lowercase().contains("address already in use")
                            || trimmed.to_ascii_lowercase().contains("cannot assign");
                        if keep {
                            let truncated: String =
                                line.chars().take(MAX_STDERR_LINE_BYTES).collect();
                            if let Ok(mut guard) = sink.lock() {
                                if guard.len() >= MAX_STDERR_LINES {
                                    guard.remove(0);
                                }
                                guard.push(truncated);
                            }
                        }
                    }
                })
                .ok()
        });

        let mut tunnel = Self {
            child,
            stderr_lines,
            stderr_cursor: 0,
            stderr_thread,
            local_port: config.local_port,
            ipv6_bound: config.bind_ipv6,
        };

        let deadline = Instant::now() + startup_timeout;
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, config.local_port));

        loop {
            if let Ok(Some(_)) = tunnel.child.try_wait() {
                tunnel.join_stderr_briefly();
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
            // and entered its forwarding session (prevents racing with an
            // unrelated Mac process already listening on `local_port`).
            if local_bound.load(Ordering::Acquire)
                && session_ready.load(Ordering::Acquire)
                && let Ok(mut stream) =
                    TcpStream::connect_timeout(&addr, Duration::from_millis(250))
            {
                // `ssh` has bound our local port. Peek briefly without sending
                // bytes: if nothing is listening on the remote host's
                // `127.0.0.1:<remote_port>`, `sshd` rejects the channel
                // immediately and `ssh` closes `stream` with EOF + stderr
                // `open failed: connect failed: Connection refused`.
                let _ = stream.set_read_timeout(Some(Duration::from_millis(220)));
                let mut byte = [0u8; 1];
                let got_eof = matches!(stream.read(&mut byte), Ok(0));
                drop(stream);
                if got_eof {
                    thread::sleep(Duration::from_millis(40));
                    let stderr = tunnel.stderr_snapshot();
                    let lower = stderr.to_ascii_lowercase();
                    if lower.contains("administratively prohibited") {
                        tunnel.stop();
                        return Err(ForwardError::HostForwardingDisabled {
                            host: host.to_owned(),
                            detail: summarize_stderr(&stderr),
                        });
                    }
                    if lower.contains("open failed") || lower.contains("connect failed") {
                        tunnel.stop();
                        return Err(ForwardError::NothingListening {
                            host: host.to_owned(),
                            remote_port: config.remote_port,
                        });
                    }
                }
                tunnel.stderr_cursor = tunnel.stderr_count();
                return Ok(tunnel);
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
                self.join_stderr_briefly();
                let stderr = self.stderr_snapshot();
                Some(classify_ssh_stderr(host, self.local_port, remote_port, &stderr))
            }
            Ok(None) => None,
            Err(err) => Some(ForwardError::Other { detail: format!("failed checking ssh: {err}") }),
        }
    }

    /// Inspect new stderr lines emitted while running (e.g. if the remote dev
    /// server stopped listening after the tunnel came up).
    pub fn poll_runtime_error(&mut self, host: &str, remote_port: u16) -> Option<ForwardError> {
        let new_lines = {
            let guard = self.stderr_lines.lock().ok()?;
            if guard.len() <= self.stderr_cursor {
                return None;
            }
            let slice = guard[self.stderr_cursor..].join("\n");
            self.stderr_cursor = guard.len();
            slice
        };
        let lower = new_lines.to_ascii_lowercase();
        if lower.contains("administratively prohibited") {
            return Some(ForwardError::HostForwardingDisabled {
                host: host.to_owned(),
                detail: summarize_stderr(&new_lines),
            });
        }
        if lower.contains("open failed: connect failed")
            || (lower.contains("channel") && lower.contains("connect failed"))
        {
            return Some(ForwardError::NothingListening { host: host.to_owned(), remote_port });
        }
        None
    }

    /// Cleanly terminate and reap the `ssh` child process.
    pub fn stop(&mut self) {
        if let Ok(Some(_)) = self.child.try_wait() {
            self.join_stderr_briefly();
            return;
        }
        #[cfg(unix)]
        {
            let pid = self.child.id() as libc::pid_t;
            if pid > 0 {
                // SAFETY: sending SIGTERM to our own child process.
                unsafe {
                    libc::kill(pid, libc::SIGTERM);
                }
            }
            let deadline = Instant::now() + Duration::from_millis(400);
            while Instant::now() < deadline {
                if let Ok(Some(_)) = self.child.try_wait() {
                    self.join_stderr_briefly();
                    return;
                }
                thread::sleep(Duration::from_millis(15));
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.join_stderr_briefly();
    }

    fn stderr_count(&self) -> usize {
        self.stderr_lines.lock().map(|g| g.len()).unwrap_or(0)
    }

    fn stderr_snapshot(&self) -> String {
        self.stderr_lines.lock().map(|g| g.join("\n")).unwrap_or_default()
    }

    fn join_stderr_briefly(&mut self) {
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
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
}
