//! This Mac's ssh-agent, forwarded to an SSH host so that git there can use
//! the keys this Mac holds (a passphrase-protected key there cannot be
//! unlocked by the programs herdr-core runs, which have no agent of their own).
//!
//! It is OpenSSH's own agent forwarding (`ForwardAgent`), not a raw socket
//! tunnel, so the agent here knows the requests come from a forwarded
//! session and keeps the restrictions it applies to those (OpenSSH's
//! `session-bind`, refusing remote requests to load PKCS#11 or FIDO
//! providers). One `ssh` per host keeps a session open whose remote command
//! (`AGENT_LINK_SCRIPT`) points a fixed path at the socket sshd made for
//! the session, and takes the link away when the session ends. Programs
//! there are given the fixed path (`SSH_AUTH_SOCK`), so a terminal started
//! with it keeps working when the session is started again.
//!
//! The path is under `~/.local/share/tempest/ssh-agent/`, in a directory
//! only the user can enter, and its name is this installation's id and one
//! for the machine (`socket_name`), so two installations, or two machine
//! names for the same account, never take each other's link.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::ssh::{
    TunnelProcessTracker, classify_ssh_stderr, parse_ssh_destination, signal_process_group,
    summarize_stderr,
};

/// The variable that names the agent's socket, here and there.
pub const SSH_AUTH_SOCK: &str = "SSH_AUTH_SOCK";

/// Where the links are made on a host, below its `$HOME`.
pub const REMOTE_SOCKET_DIR_REL: &str = ".local/share/tempest/ssh-agent";

/// `sun_path` holds 104 bytes on macOS and 108 on Linux.
const MAX_SOCKET_PATH: usize = 100;

/// What [`AGENT_LINK_SCRIPT`] prints once the link is in place.
const READY_LINE: &str = "TEMPEST-AGENT-READY";
/// What it prints when sshd gave the session no agent.
const NO_AGENT_LINE: &str = "TEMPEST-AGENT-NONE";

/// The remote command of the forwarding session, with the link's path as
/// `$1`: makes the directory (private to the user), points the link at the
/// session's agent socket, says so, and waits for the session to end (its
/// input closes), then takes the link away if it is still this session's.
/// Anything at the path that is not a socket or a link is left alone and
/// reported. Holds no single quote: it is sent quoted in them.
pub const AGENT_LINK_SCRIPT: &str = "\
set -u
link=$1
dir=${link%/*}
umask 077
mkdir -p \"$dir\" || exit 1
chmod 700 \"$dir\" || exit 1
if [ -z \"${SSH_AUTH_SOCK-}\" ] || [ ! -S \"$SSH_AUTH_SOCK\" ]; then
  echo TEMPEST-AGENT-NONE
  exit 3
fi
if [ -d \"$link\" ] || { [ -e \"$link\" ] && [ ! -S \"$link\" ] && [ ! -L \"$link\" ]; }; then
  echo \"$link is there and is not a socket\" >&2
  exit 2
fi
tmp=\"$link.$$\"
if ! { ln -s \"$SSH_AUTH_SOCK\" \"$tmp\" && mv -f \"$tmp\" \"$link\"; }; then
  rm -f \"$tmp\"
  exit 1
fi
echo TEMPEST-AGENT-READY
cat >/dev/null
if [ \"$(readlink \"$link\" 2>/dev/null)\" = \"$SSH_AUTH_SOCK\" ]; then
  rm -f \"$link\"
fi";

/// FNV-1a: a short, stable name for a machine whatever its name holds.
fn short_hash(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{:08x}", (hash >> 32) as u32 ^ hash as u32)
}

/// The link's file name for this installation (`client_id`, from
/// `hosts.json`) and `machine`, or none if the id cannot be used in a path.
pub fn socket_name(client_id: &str, machine: &str) -> Option<String> {
    (!client_id.is_empty()
        && client_id.len() <= 32
        && client_id.bytes().all(|b| b.is_ascii_alphanumeric()))
    .then(|| format!("{client_id}-{}", short_hash(machine)))
}

/// A path that can be a socket's, and can be sent in a remote command and
/// in `ssh -o`: absolute, short enough, and of plain characters only.
fn usable_socket_path(path: &str) -> bool {
    path.starts_with('/')
        && path.len() <= MAX_SOCKET_PATH
        && !path.contains("/../")
        && path.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'+' | b'@')
        })
}

/// The link's path on a host whose `$HOME` is `home`.
pub fn socket_path(home: &str, name: &str) -> Result<String, String> {
    let home = home.trim_end_matches('\n').trim_end_matches('/');
    if !home.starts_with('/') && !home.is_empty() {
        return Err(format!("The host's home folder is not a full path: {home:?}"));
    }
    let path = format!("{home}/{REMOTE_SOCKET_DIR_REL}/{name}.sock");
    if usable_socket_path(&path) {
        Ok(path)
    } else if path.len() > MAX_SOCKET_PATH {
        Err(format!("The agent's socket there would have too long a path: {path}"))
    } else {
        Err(format!("The agent's socket cannot be put in that host's home folder: {home}"))
    }
}

/// Whether `path` (from `hosts.json`) is one a link may be at.
pub fn is_socket_path(path: &str) -> bool {
    usable_socket_path(path) && path.contains(REMOTE_SOCKET_DIR_REL)
}

/// This Mac's ssh-agent socket: `SSH_AUTH_SOCK` as Tempest was given it.
pub fn local_agent_socket() -> Result<String, String> {
    let Some(path) = std::env::var_os(SSH_AUTH_SOCK) else {
        return Err("This Mac has no ssh-agent for Tempest to forward (SSH_AUTH_SOCK is not set)."
            .to_owned());
    };
    let path = path.to_string_lossy().into_owned();
    if !usable_socket_path(&path) {
        return Err(format!("This Mac's ssh-agent socket cannot be forwarded: {path}"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt as _;
        match std::fs::metadata(&path) {
            Ok(meta) if meta.file_type().is_socket() => {}
            _ => {
                return Err(format!(
                    "This Mac's ssh-agent is not running (nothing listens at {path})."
                ));
            }
        }
    }
    Ok(path)
}

/// The arguments for `ssh` that keep the forwarding session to `target`,
/// with the link at `remote_socket` and this Mac's agent at `local_socket`.
pub fn build_agent_forward_args(
    host: &str,
    target: &str,
    remote_socket: &str,
    local_socket: &str,
    extra_args: &[String],
) -> Result<Vec<String>, String> {
    if !usable_socket_path(remote_socket) || !usable_socket_path(local_socket) {
        return Err("The agent's socket paths cannot be forwarded".to_owned());
    }
    let (port, destination) =
        parse_ssh_destination(host, target).map_err(|error| error.to_string())?;
    let mut args: Vec<String> = [
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=3",
        "-o",
        "ConnectTimeout=10",
        "-o",
        "ControlMaster=no",
        "-o",
        "ControlPath=none",
        "-o",
        "ControlPersist=no",
        "-o",
        "ForkAfterAuthentication=no",
        // No port forwards from ssh_config: they could open listeners the
        // user did not ask for here, or fail on ports the user's own
        // sessions hold.
        "-o",
        "ClearAllForwardings=yes",
        "-o",
        "ForwardX11=no",
        "-o",
        "RequestTTY=no",
        // The command below is the session's, not one from ssh_config.
        "-o",
        "RemoteCommand=none",
        "-o",
        "PermitLocalCommand=no",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    // OpenSSH's own agent forwarding, from this socket.
    args.push("-o".to_owned());
    args.push(format!("ForwardAgent={local_socket}"));
    if let Some(port) = port {
        args.push("-p".to_owned());
        args.push(port.to_string());
    }
    args.extend(extra_args.iter().cloned());
    args.push("--".to_owned());
    args.push(destination);
    // One string, which the user's login shell there reads: the script in
    // single quotes (it holds none), the path of plain characters only.
    args.push(format!("/bin/sh -c '{AGENT_LINK_SCRIPT}' tempest-agent {remote_socket}"));
    Ok(args)
}

const PENDING: u8 = 0;
const READY: u8 = 1;
const NO_AGENT: u8 = 2;
const MAX_STDERR_LINES: usize = 32;

/// Why a forward could not start, or ended, from what `ssh` said.
fn describe_failure(host: &str, stderr: &str) -> String {
    let classified = classify_ssh_stderr(host, 0, 0, stderr).to_string();
    let summary = summarize_stderr(stderr);
    if summary.is_empty() || classified.contains(&summary) {
        classified
    } else {
        format!("{classified} ({summary})")
    }
}

/// A running forwarding session for one host. Dropping it ends `ssh`.
pub struct AgentTunnel {
    child: Child,
    /// Held open: the session's command waits for it to close.
    stdin: Option<ChildStdin>,
    pid: u32,
    host: String,
    tracker: Option<Arc<TunnelProcessTracker>>,
    stderr: Arc<Mutex<Vec<String>>>,
    stopped: bool,
}

impl AgentTunnel {
    /// Start `ssh` with `args` (from [`build_agent_forward_args`]) and wait
    /// until the link is in place on the host, it fails, `cancel` is set,
    /// or `timeout`.
    pub fn start(
        host: &str,
        ssh_binary: &PathBuf,
        args: &[String],
        timeout: Duration,
        cancel: Arc<AtomicBool>,
        tracker: Option<Arc<TunnelProcessTracker>>,
    ) -> Result<Self, String> {
        const CANCELLED: &str = "The forward was stopped";
        let guard = match &tracker {
            Some(t) => Some(t.begin_start().ok_or("Tempest is quitting")?),
            None => None,
        };
        if cancel.load(Ordering::Acquire) {
            return Err(CANCELLED.to_owned());
        }
        let mut cmd = Command::new(ssh_binary);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("SSH_ASKPASS_REQUIRE", "never")
            .env_remove("SSH_ASKPASS")
            .env_remove("DISPLAY");
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            cmd.process_group(0);
        }
        let mut child = cmd
            .spawn()
            .map_err(|error| format!("Could not run {}: {error}", ssh_binary.display()))?;
        let pid = child.id();
        if let (Some(t), Some(guard)) = (&tracker, guard)
            && t.register_from_guard(pid, guard)
        {
            let _ = child.wait();
            t.unregister(pid);
            return Err("Tempest is quitting".to_owned());
        }
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let state = Arc::new(AtomicU8::new(PENDING));
        if let Some(pipe) = child.stdout.take() {
            let state = Arc::clone(&state);
            let _ = thread::Builder::new().name("tempest-ssh-agent-out".into()).spawn(move || {
                // Read to the end, so ssh never blocks on its output.
                for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                    match line.trim() {
                        READY_LINE => state.store(READY, Ordering::Release),
                        NO_AGENT_LINE => state.store(NO_AGENT, Ordering::Release),
                        _ => {}
                    }
                }
            });
        }
        if let Some(pipe) = child.stderr.take() {
            let lines = Arc::clone(&stderr);
            let _ = thread::Builder::new().name("tempest-ssh-agent-err".into()).spawn(move || {
                for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                    let mut kept = lines.lock().unwrap_or_else(|e| e.into_inner());
                    if kept.len() >= MAX_STDERR_LINES {
                        kept.remove(0);
                    }
                    kept.push(line.chars().take(512).collect());
                }
            });
        }
        let stdin = child.stdin.take();
        let mut tunnel =
            Self { child, stdin, pid, host: host.to_owned(), tracker, stderr, stopped: false };
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.load(Ordering::Acquire) {
                tunnel.stop();
                return Err(CANCELLED.to_owned());
            }
            match state.load(Ordering::Acquire) {
                READY => return Ok(tunnel),
                NO_AGENT => {
                    tunnel.stop();
                    return Err(format!(
                        "{host} did not take the forwarded agent (its sshd may have AllowAgentForwarding off)."
                    ));
                }
                _ => {}
            }
            if let Ok(Some(_)) = tunnel.child.try_wait() {
                // Let the readers catch up with what it said last.
                thread::sleep(Duration::from_millis(50));
                if state.load(Ordering::Acquire) != PENDING {
                    continue;
                }
                let said = tunnel.stderr_text();
                tunnel.stop();
                return Err(describe_failure(host, &said));
            }
            if Instant::now() >= deadline {
                let said = tunnel.stderr_text();
                tunnel.stop();
                return Err(if said.trim().is_empty() {
                    format!("{host} did not answer in time to forward the ssh-agent")
                } else {
                    describe_failure(host, &said)
                });
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn stderr_text(&self) -> String {
        self.stderr.lock().map(|lines| lines.join("\n")).unwrap_or_default()
    }

    fn wait_exit(&mut self, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return true;
            }
            thread::sleep(Duration::from_millis(15));
        }
        false
    }

    /// Why it ended, once `ssh` has exited; none while it runs.
    pub fn exited(&mut self) -> Option<String> {
        match self.child.try_wait() {
            Ok(None) => None,
            Ok(Some(_)) => {
                self.unregister();
                Some(describe_failure(&self.host, &self.stderr_text()))
            }
            Err(error) => Some(format!("Could not check on ssh: {error}")),
        }
    }

    /// End `ssh`: its input is closed first (the session's command then
    /// takes the link away), then it is asked, then made to.
    pub fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.stdin = None;
        if !self.wait_exit(Duration::from_millis(300)) {
            signal_process_group(self.pid, false);
            if !self.wait_exit(Duration::from_millis(350)) {
                signal_process_group(self.pid, true);
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
        self.unregister();
    }

    fn unregister(&self) {
        if let Some(tracker) = &self.tracker {
            tracker.unregister(self.pid);
        }
    }
}

impl Drop for AgentTunnel {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_names_tell_installations_and_machines_apart() {
        let name = socket_name("aa2246fd5b6e", "box").unwrap();
        assert!(name.starts_with("aa2246fd5b6e-"));
        assert_eq!(socket_name("aa2246fd5b6e", "box"), Some(name.clone()));
        assert_ne!(socket_name("aa2246fd5b6e", "other"), Some(name.clone()));
        assert_ne!(socket_name("bb2246fd5b6e", "box"), Some(name));
        for bad in ["", "a-b", "a/b", &"x".repeat(33)] {
            assert_eq!(socket_name(bad, "box"), None, "{bad:?}");
        }
    }

    #[test]
    fn socket_paths_are_plain_absolute_and_short() {
        let path = socket_path("/home/me\n", "id-1234abcd").unwrap();
        assert_eq!(path, "/home/me/.local/share/tempest/ssh-agent/id-1234abcd.sock");
        assert!(is_socket_path(&path));
        assert!(!is_socket_path("/tmp/elsewhere.sock"));
        assert!(socket_path("relative", "x").is_err());
        assert!(socket_path("/home/a b", "x").is_err());
        assert!(socket_path("/home/it's", "x").is_err());
        assert!(socket_path(&format!("/{}", "x".repeat(80)), "x").is_err());
    }

    #[test]
    fn builds_a_native_agent_forward_and_no_port_forwards() {
        let args =
            build_agent_forward_args("box", "me@box:2222", "/h/s.sock", "/tmp/agent", &[]).unwrap();
        let joined = args.join(" ");
        assert!(joined.contains("ForwardAgent=/tmp/agent"));
        assert!(joined.contains("ClearAllForwardings=yes"));
        assert!(joined.contains("BatchMode=yes"));
        assert!(joined.contains("RemoteCommand=none"));
        assert!(!args.iter().any(|a| matches!(a.as_str(), "-L" | "-R" | "-D" | "-N")));
        let command = args.last().unwrap();
        assert!(command.starts_with("/bin/sh -c '"));
        assert!(command.ends_with("' tempest-agent /h/s.sock"));
        assert!(!AGENT_LINK_SCRIPT.contains('\''));
        assert_eq!(&args[args.len() - 5..args.len() - 1], ["-p", "2222", "--", "me@box"]);
        assert!(build_agent_forward_args("box", "-oProxyCommand=x", "/h/s", "/t", &[]).is_err());
        assert!(build_agent_forward_args("box", "box", "/h/s;x", "/t", &[]).is_err());
    }

    /// Runs the link script as sshd would, with `agent` as the session's
    /// agent socket.
    fn run_link_script(link: &str, agent: Option<&str>) -> Child {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", AGENT_LINK_SCRIPT, "tempest-agent", link])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        match agent {
            Some(agent) => cmd.env(SSH_AUTH_SOCK, agent),
            None => cmd.env_remove(SSH_AUTH_SOCK),
        };
        cmd.spawn().unwrap()
    }

    fn first_line(child: &mut Child) -> String {
        let mut line = String::new();
        BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut line).unwrap();
        line.trim().to_owned()
    }

    #[cfg(unix)]
    #[test]
    fn the_link_points_at_the_session_agent_while_it_lasts() {
        use std::os::unix::fs::PermissionsExt as _;
        // Short paths: a socket's has to fit in `sun_path`.
        let dir = tempfile::Builder::new().prefix("tsa").tempdir_in("/tmp").unwrap();
        let agent = dir.path().join("agent");
        let _listener = std::os::unix::net::UnixListener::bind(&agent).unwrap();
        let agent = agent.display().to_string();
        let link = dir.path().join("d/x.sock").display().to_string();

        // A link left by an earlier session is replaced.
        std::fs::create_dir_all(dir.path().join("d")).unwrap();
        std::os::unix::fs::symlink("/nowhere", &link).unwrap();
        let mut child = run_link_script(&link, Some(&agent));
        assert_eq!(first_line(&mut child), READY_LINE);
        assert_eq!(std::fs::read_link(&link).unwrap().display().to_string(), agent);
        let mode = std::fs::metadata(dir.path().join("d")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        // Its input closed (the session ended), the link goes.
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        assert!(std::fs::symlink_metadata(&link).is_err());

        // A link another session has made since is left to it.
        let mut child = run_link_script(&link, Some(&agent));
        assert_eq!(first_line(&mut child), READY_LINE);
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("/other-session", &link).unwrap();
        drop(child.stdin.take());
        child.wait().unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap().display().to_string(), "/other-session");
        std::fs::remove_file(&link).unwrap();

        // No agent in the session: said, and nothing made.
        let mut child = run_link_script(&link, None);
        assert_eq!(first_line(&mut child), NO_AGENT_LINE);
        assert_eq!(child.wait().unwrap().code(), Some(3));

        // Something else at the path is left alone.
        std::fs::write(&link, "not a socket").unwrap();
        let mut child = run_link_script(&link, Some(&agent));
        drop(child.stdin.take());
        assert_eq!(child.wait().unwrap().code(), Some(2));
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "not a socket");
    }

    /// The script is written by a short-lived `sh`, never by this process:
    /// on Linux, a test thread that forks while this one holds the file
    /// open for writing would leave a copy of that handle in its child
    /// until it execs, and running the script then fails with "Text file
    /// busy".
    fn fake_ssh(dir: &std::path::Path, body: &str) -> PathBuf {
        use std::io::Write as _;

        let path = dir.join("ssh");
        let mut writer = std::process::Command::new("/bin/sh")
            .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
            .arg(&path)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        writer.stdin.take().unwrap().write_all(format!("#!/bin/sh\n{body}\n").as_bytes()).unwrap();
        assert!(writer.wait().unwrap().success());
        path
    }

    fn no_cancel() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    #[test]
    fn a_tunnel_is_ready_when_the_link_is_made_and_stops_when_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = fake_ssh(dir.path(), "echo TEMPEST-AGENT-READY\nexec cat >/dev/null");
        let tracker = Arc::new(TunnelProcessTracker::new());
        let mut tunnel = AgentTunnel::start(
            "box",
            &ssh,
            &[],
            Duration::from_secs(5),
            no_cancel(),
            Some(tracker.clone()),
        )
        .unwrap();
        assert_eq!(tracker.active_count(), 1);
        assert!(tunnel.exited().is_none());
        drop(tunnel);
        assert_eq!(tracker.active_count(), 0);
    }

    #[test]
    fn a_refused_forward_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = fake_ssh(dir.path(), "echo TEMPEST-AGENT-NONE\nexit 3");
        let error = AgentTunnel::start("box", &ssh, &[], Duration::from_secs(5), no_cancel(), None)
            .err()
            .expect("refused");
        assert!(error.contains("AllowAgentForwarding"), "{error}");

        let ssh =
            fake_ssh(dir.path(), "echo 'me@box: Permission denied (publickey).' >&2\nexit 255");
        let error = AgentTunnel::start("box", &ssh, &[], Duration::from_secs(5), no_cancel(), None)
            .err()
            .expect("refused");
        assert!(error.to_ascii_lowercase().contains("permission denied"), "{error}");
    }

    #[test]
    fn a_cancelled_start_ends_ssh_before_it_is_ready() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = fake_ssh(dir.path(), "exec sleep 30");
        let tracker = Arc::new(TunnelProcessTracker::new());
        let cancel = no_cancel();
        let flag = cancel.clone();
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            flag.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let error = AgentTunnel::start(
            "box",
            &ssh,
            &[],
            Duration::from_secs(20),
            cancel,
            Some(tracker.clone()),
        )
        .err()
        .expect("cancelled");
        canceller.join().unwrap();
        assert!(error.contains("stopped"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(tracker.active_count(), 0);
        // Set before the start, nothing is run at all.
        let cancel = Arc::new(AtomicBool::new(true));
        assert!(
            AgentTunnel::start("box", &ssh, &[], Duration::from_secs(5), cancel, None).is_err()
        );
    }

    #[test]
    fn a_tunnel_that_ends_reports_it() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = fake_ssh(
            dir.path(),
            "echo TEMPEST-AGENT-READY\nsleep 0.3\necho 'client_loop: send disconnect: Broken pipe' >&2\nexit 255",
        );
        let mut tunnel =
            AgentTunnel::start("box", &ssh, &[], Duration::from_secs(5), no_cancel(), None)
                .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let why = loop {
            if let Some(why) = tunnel.exited() {
                break why;
            }
            assert!(Instant::now() < deadline, "ssh should have ended");
            thread::sleep(Duration::from_millis(20));
        };
        assert!(!why.is_empty());
    }
}
