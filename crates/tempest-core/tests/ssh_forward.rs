//! Integration tests for the `ssh -N -L` carrying process against a real,
//! disposable `sshd` running in a scratch directory (never touches `~/.ssh`).
//! Skipped cleanly when `sshd` / `ssh` / `ssh-keygen` or loopback sockets are
//! unavailable (e.g. inside a restricted sandbox).

use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use tempest_core::port_forward::ForwardError;
use tempest_core::port_forward::ssh::{SshForwardConfig, SshTunnel, TunnelProcessTracker};

struct ScratchSshd {
    port: u16,
    ssh_config: PathBuf,
    wrong_key_config: PathBuf,
    child: Child,
    _dir: tempfile::TempDir,
}

impl ScratchSshd {
    fn start() -> Option<Self> {
        let sshd = Path::new("/usr/sbin/sshd");
        let ssh_keygen = Path::new("/usr/bin/ssh-keygen");
        let ssh = Path::new("/usr/bin/ssh");
        if !sshd.is_file() || !ssh_keygen.is_file() || !ssh.is_file() {
            eprintln!("skipped: ssh/sshd/ssh-keygen not found");
            return None;
        }
        // Pick a free port for sshd (and immediately check if loopback binding is permitted).
        let probe = match TcpListener::bind((Ipv4Addr::LOCALHOST, 0)) {
            Ok(l) => l,
            Err(err) => {
                eprintln!("skipped: loopback bind unavailable ({err})");
                return None;
            }
        };
        let port = probe.local_addr().ok()?.port();
        drop(probe);

        let dir = tempfile::Builder::new().prefix("t3-sshd-").tempdir_in("/tmp").ok()?;
        let host_key = dir.path().join("host_ed25519");
        let user_key = dir.path().join("user_ed25519");
        let wrong_key = dir.path().join("wrong_ed25519");

        for key in [&host_key, &user_key, &wrong_key] {
            let status = Command::new(ssh_keygen)
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(key)
                .status()
                .ok()?;
            if !status.success() {
                eprintln!("skipped: ssh-keygen failed");
                return None;
            }
        }

        let sshd_config = dir.path().join("sshd_config");
        let cfg_text = format!(
            "Port {port}\n\
             ListenAddress 127.0.0.1\n\
             HostKey {}\n\
             AuthorizedKeysFile {}.pub\n\
             PidFile {}\n\
             StrictModes no\n\
             PasswordAuthentication no\n\
             KbdInteractiveAuthentication no\n\
             UsePAM no\n\
             AllowTcpForwarding yes\n\
             PermitTunnel no\n\
             Subsystem sftp internal-sftp\n",
            host_key.display(),
            user_key.display(),
            dir.path().join("sshd.pid").display(),
        );
        std::fs::write(&sshd_config, cfg_text).ok()?;

        // Pre-populate known_hosts so BatchMode ssh verifies the scratch host key cleanly.
        let host_pub = std::fs::read_to_string(dir.path().join("host_ed25519.pub")).ok()?;
        let known_hosts = dir.path().join("known_hosts");
        std::fs::write(&known_hosts, format!("[127.0.0.1]:{port} {}", host_pub.trim())).ok()?;

        let ssh_config = dir.path().join("ssh_config");
        std::fs::write(
            &ssh_config,
            format!(
                "Host scratch-host\n\
                 \tHostName 127.0.0.1\n\
                 \tPort {port}\n\
                 \tIdentityFile {}\n\
                 \tIdentitiesOnly yes\n\
                 \tUserKnownHostsFile {}\n\
                 \tStrictHostKeyChecking yes\n",
                user_key.display(),
                known_hosts.display(),
            ),
        )
        .ok()?;

        let wrong_key_config = dir.path().join("ssh_config_wrong");
        std::fs::write(
            &wrong_key_config,
            format!(
                "Host scratch-host\n\
                 \tHostName 127.0.0.1\n\
                 \tPort {port}\n\
                 \tIdentityFile {}\n\
                 \tIdentitiesOnly yes\n\
                 \tUserKnownHostsFile {}\n\
                 \tStrictHostKeyChecking yes\n",
                wrong_key.display(),
                known_hosts.display(),
            ),
        )
        .ok()?;

        let mut child = Command::new(sshd)
            .args(["-D", "-e", "-f"])
            .arg(&sshd_config)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .ok()?;

        let deadline = Instant::now() + Duration::from_secs(15);
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        loop {
            if let Ok(Some(_)) = child.try_wait() {
                eprintln!("skipped: unprivileged sshd exited early on this host");
                return None;
            }
            if TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_ok() {
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                eprintln!("skipped: scratch sshd did not start listening in time");
                return None;
            }
            thread::sleep(Duration::from_millis(30));
        }

        // Verify a basic BatchMode ssh handshake succeeds (skips cleanly if macOS
        // PAM/Remote Login policy rejects unprivileged sshd logins).
        let check = Command::new(ssh)
            .args([
                "-F",
                &ssh_config.to_string_lossy(),
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=3",
                "scratch-host",
                "true",
            ])
            .stdin(Stdio::null())
            .output()
            .ok()?;
        if !check.status.success() {
            let _ = child.kill();
            let _ = child.wait();
            eprintln!(
                "skipped: scratch sshd login rejected ({})",
                String::from_utf8_lossy(&check.stderr).trim()
            );
            return None;
        }

        Some(Self { port, ssh_config, wrong_key_config, child, _dir: dir })
    }

    fn config_for(&self, local_port: u16, remote_port: u16) -> SshForwardConfig {
        let mut cfg = SshForwardConfig::new("scratch-host", local_port, remote_port);
        cfg.ssh_binary = PathBuf::from("/usr/bin/ssh");
        cfg.extra_args = vec!["-F".into(), self.ssh_config.to_string_lossy().into_owned()];
        cfg
    }
}

impl Drop for ScratchSshd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_loopback_port() -> u16 {
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    l.local_addr().unwrap().port()
}

#[test]
fn forwards_http_over_real_ssh_and_classifies_errors() {
    let Some(sshd) = ScratchSshd::start() else {
        return;
    };
    let _ = sshd.port;

    // 1. Start a tiny HTTP responder simulating a dev server on the host.
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let remote_port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop_server = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop_server);
    let server_thread = thread::spawn(move || {
        let mut handlers = Vec::new();
        while !stop_flag.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let stop = Arc::clone(&stop_flag);
                    handlers.push(thread::spawn(move || {
                        // On macOS, `accept()` inherits `O_NONBLOCK` from a non-blocking
                        // `TcpListener`, causing `SO_RCVTIMEO` to be ignored and `read()`
                        // to return `WouldBlock` immediately.
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        let mut buf = Vec::with_capacity(512);
                        let mut chunk = [0u8; 512];
                        let deadline = Instant::now() + Duration::from_secs(5);
                        while buf.len() < 4096
                            && Instant::now() < deadline
                            && !stop.load(Ordering::Acquire)
                        {
                            match stream.read(&mut chunk) {
                                Ok(0) => break,
                                Ok(n) => {
                                    buf.extend_from_slice(&chunk[..n]);
                                    if buf.windows(4).any(|w| w == b"\r\n\r\n")
                                        || buf.windows(2).any(|w| w == b"\n\n")
                                    {
                                        break;
                                    }
                                }
                                Err(err)
                                    if matches!(
                                        err.kind(),
                                        ErrorKind::Interrupted
                                            | ErrorKind::WouldBlock
                                            | ErrorKind::TimedOut
                                    ) => {}
                                Err(_) => return,
                            }
                        }
                        if !buf.is_empty() {
                            let _ = stream.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 14\r\nConnection: close\r\n\r\nhello-from-ssh",
                            );
                            let _ = stream.flush();
                        }
                    }));
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
        for h in handlers {
            let _ = h.join();
        }
    });

    // Forward onto a distinct free local port and verify HTTP round-trip.
    let local_port = free_loopback_port();
    let cfg = sshd.config_for(local_port, remote_port);
    let tunnel = SshTunnel::start_with_fallback("scratch-host", &cfg, Duration::from_secs(10))
        .expect("ssh tunnel should start");
    assert_eq!(tunnel.local_port, local_port);

    let mut client = TcpStream::connect_timeout(
        &SocketAddr::from((Ipv4Addr::LOCALHOST, local_port)),
        Duration::from_secs(2),
    )
    .expect("connect to forwarded IPv4 loopback");
    client.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
    let mut body = String::new();
    client.read_to_string(&mut body).unwrap();
    assert!(body.contains("hello-from-ssh"), "unexpected response: {body:?}");

    if tunnel.ipv6_bound {
        let mut client6 = TcpStream::connect_timeout(
            &SocketAddr::from((Ipv6Addr::LOCALHOST, local_port)),
            Duration::from_secs(2),
        )
        .expect("connect to forwarded IPv6 loopback");
        client6.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let mut body6 = String::new();
        client6.read_to_string(&mut body6).unwrap();
        assert!(body6.contains("hello-from-ssh"), "unexpected IPv6 response: {body6:?}");
    }

    // Dropping the tunnel terminates ssh cleanly and frees the local port.
    drop(tunnel);
    let dead_deadline = Instant::now() + Duration::from_secs(10);
    while TcpStream::connect_timeout(
        &SocketAddr::from((Ipv4Addr::LOCALHOST, local_port)),
        Duration::from_millis(50),
    )
    .is_ok()
    {
        assert!(Instant::now() < dead_deadline, "local forwarded port should close on drop");
        thread::sleep(Duration::from_millis(25));
    }

    // 2. Nothing listening on remote port -> classified as NothingListening.
    let closed_remote = free_loopback_port();
    let local_for_closed = free_loopback_port();
    let cfg_closed = sshd.config_for(local_for_closed, closed_remote);
    let err = SshTunnel::start_with_fallback("scratch-host", &cfg_closed, Duration::from_secs(10))
        .err()
        .expect("closed remote port should fail");
    assert!(
        matches!(err, ForwardError::NothingListening { remote_port, .. } if remote_port == closed_remote),
        "expected NothingListening, got: {err:?}"
    );

    // 3. Unauthorized key under BatchMode=yes -> AuthRequired without hanging.
    let mut cfg_bad_auth = SshForwardConfig::new("scratch-host", free_loopback_port(), remote_port);
    cfg_bad_auth.ssh_binary = PathBuf::from("/usr/bin/ssh");
    cfg_bad_auth.extra_args =
        vec!["-F".into(), sshd.wrong_key_config.to_string_lossy().into_owned()];
    let err =
        SshTunnel::start_with_fallback("scratch-host", &cfg_bad_auth, Duration::from_secs(10))
            .err()
            .expect("wrong key should fail");
    assert!(
        matches!(err, ForwardError::AuthRequired { .. }),
        "expected AuthRequired, got: {err:?}"
    );

    // 4. Local port taken -> ExitOnForwardFailure=yes produces LocalPortTaken.
    let blocker = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let busy_local = blocker.local_addr().unwrap().port();
    let mut cfg_busy = sshd.config_for(busy_local, remote_port);
    cfg_busy.bind_ipv6 = false;
    let err = SshTunnel::start("scratch-host", &cfg_busy, Duration::from_secs(10))
        .err()
        .expect("busy local port should fail");
    assert!(
        matches!(err, ForwardError::LocalPortTaken { local_port, .. } if local_port == busy_local),
        "expected LocalPortTaken, got: {err:?}"
    );
    drop(blocker);

    // 5. IPv4-only tunnel reports `ipv6_bound == false` and only binds 127.0.0.1.
    let v4_local = free_loopback_port();
    let mut cfg_v4 = sshd.config_for(v4_local, remote_port);
    cfg_v4.bind_ipv6 = false;
    let tracker = Arc::new(TunnelProcessTracker::new());
    let v4_tunnel = SshTunnel::start_cancellable(
        "scratch-host",
        &cfg_v4,
        Duration::from_secs(10),
        Arc::new(AtomicBool::new(false)),
        Some(Arc::clone(&tracker)),
    )
    .expect("IPv4-only tunnel should start");
    assert!(!v4_tunnel.ipv6_bound, "IPv4-only tunnel must not claim ipv6_bound");
    assert_eq!(tracker.active_count(), 1);
    drop(v4_tunnel);
    assert_eq!(tracker.active_count(), 0, "dropping tunnel must unregister its PID");

    // 6. Cancelling during startup aborts cleanly and leaves zero tracked children.
    let slow_cancel = Arc::new(AtomicBool::new(false));
    let cancel_trigger = Arc::clone(&slow_cancel);
    let cancel_tracker = Arc::new(TunnelProcessTracker::new());
    let cancel_local = free_loopback_port();
    let mut cfg_slow = sshd.config_for(cancel_local, remote_port);
    // Use ProxyCommand sleep so ssh stays mid-handshake until cancelled.
    cfg_slow.extra_args.push("-o".into());
    cfg_slow.extra_args.push("ProxyCommand=sleep 30".into());
    let trigger_thread = thread::spawn(move || {
        thread::sleep(Duration::from_millis(120));
        cancel_trigger.store(true, Ordering::Release);
    });
    let cancel_err = SshTunnel::start_cancellable(
        "scratch-host",
        &cfg_slow,
        Duration::from_secs(10),
        slow_cancel,
        Some(Arc::clone(&cancel_tracker)),
    )
    .err()
    .expect("cancelled startup must return Cancelled");
    let _ = trigger_thread.join();
    assert!(
        matches!(cancel_err, ForwardError::Cancelled),
        "expected Cancelled, got: {cancel_err:?}"
    );
    assert_eq!(cancel_tracker.active_count(), 0, "cancelled startup must reap child");

    // 7. Config requesting `ForkAfterAuthentication yes` is overridden by
    //    `-o ForkAfterAuthentication=no` so ssh cannot background itself and leak.
    let fork_cfg_path = sshd._dir.path().join("fork_ssh_config");
    let base_cfg = std::fs::read_to_string(&sshd.ssh_config).unwrap();
    std::fs::write(&fork_cfg_path, format!("{base_cfg}\n  ForkAfterAuthentication yes\n")).unwrap();
    let fork_local = free_loopback_port();
    let mut cfg_fork = SshForwardConfig::new("scratch-host", fork_local, remote_port);
    cfg_fork.ssh_binary = PathBuf::from("/usr/bin/ssh");
    cfg_fork.extra_args = vec!["-F".into(), fork_cfg_path.to_string_lossy().into_owned()];
    let fork_tunnel =
        SshTunnel::start_with_fallback("scratch-host", &cfg_fork, Duration::from_secs(10))
            .expect("ForkAfterAuthentication=no should keep ssh foregrounded");
    drop(fork_tunnel);
    let fork_dead = Instant::now() + Duration::from_secs(10);
    while TcpStream::connect_timeout(
        &SocketAddr::from((Ipv4Addr::LOCALHOST, fork_local)),
        Duration::from_millis(50),
    )
    .is_ok()
    {
        assert!(Instant::now() < fork_dead, "ForkAfterAuthentication yes must not orphan listener");
        thread::sleep(Duration::from_millis(25));
    }

    // 8. Tracker spawn-to-registration barrier waits EVEN BEYOND the
    //    `close_and_wait` timeout until the delayed worker registers its child
    //    PID, then immediately kills that child and rejects further starts.
    let gate_tracker = Arc::new(TunnelProcessTracker::new());
    let guard = gate_tracker.begin_start().expect("admit start before close");
    let t_bg = Arc::clone(&gate_tracker);
    let close_done = Arc::new(AtomicBool::new(false));
    let close_done_bg = Arc::clone(&close_done);
    let delayed_worker = thread::spawn(move || {
        // Wait until `close_and_wait` has actually entered shutdown and closed admission,
        // avoiding a race if the main thread is preempted before calling `close_and_wait`.
        let wait_closed = Instant::now() + Duration::from_secs(10);
        while t_bg.begin_start().is_some() {
            assert!(Instant::now() < wait_closed, "close_and_wait did not close admission");
            thread::sleep(Duration::from_millis(5));
        }
        // Hold the spawn barrier well past close_and_wait's 50 ms drain timeout
        // and verify `close_and_wait` remains blocked the entire time.
        thread::sleep(Duration::from_millis(180));
        assert!(
            !close_done_bg.load(Ordering::Acquire),
            "close_and_wait must wait on spawn barrier beyond the 50 ms drain timeout"
        );
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        let was_closed = t_bg.register_from_guard(pid, guard);
        assert!(was_closed, "register_from_guard must report shutdown already closed");
        let _ = child.wait();
        t_bg.unregister(pid);
    });
    gate_tracker.close_and_wait(Duration::from_millis(50));
    close_done.store(true, Ordering::Release);
    delayed_worker.join().unwrap();
    assert!(gate_tracker.begin_start().is_none(), "closed tracker must reject new starts");
    assert_eq!(gate_tracker.in_flight_starts(), 0);
    assert_eq!(gate_tracker.active_count(), 0);

    // 9. Promptly-closing remote server (accept + immediate EOF) still confirms
    //    channel open and succeeds instead of misclassifying as NothingListening.
    let prompt_eof_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let prompt_eof_port = prompt_eof_listener.local_addr().unwrap().port();
    prompt_eof_listener.set_nonblocking(true).unwrap();
    let stop_eof = Arc::clone(&stop_server);
    let eof_thread = thread::spawn(move || {
        while !stop_eof.load(Ordering::Acquire) {
            match prompt_eof_listener.accept() {
                Ok((stream, _)) => {
                    // Close immediately without writing a banner so ssh delivers EOF right after open confirm.
                    drop(stream);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    let eof_local = free_loopback_port();
    let cfg_eof = sshd.config_for(eof_local, prompt_eof_port);
    let eof_tunnel =
        SshTunnel::start_with_fallback("scratch-host", &cfg_eof, Duration::from_secs(10))
            .expect("promptly closing remote service must still confirm channel open");
    drop(eof_tunnel);

    stop_server.store(true, Ordering::Release);
    let _ = eof_thread.join();
    let _ = server_thread.join();
}
