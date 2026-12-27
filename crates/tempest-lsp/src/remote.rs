//! Running language servers on an SSH host through `herdr-core` (`hc`).
//!
//! Managed language-server installers do not run on SSH hosts: servers are
//! resolved on the host itself (project `node_modules/.bin` for npm recipes,
//! then the host's login `PATH`). Each server runs inside an ephemeral,
//! unlabeled `herdr-core` terminal hosted by a small Python stdio bridge so
//! LSP JSON-RPC bytes, stderr logs, and exit status cross `herdr-core`'s
//! framed `terminal.attach` stream cleanly without opening a second SSH
//! connection or letting PTY line discipline / VT sequences corrupt frames.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use parking_lot::RwLock;
use serde_json::{Value, json};
use tempest_hc::{AttachSink, Attachment, HcClient, RunParams};

use crate::memory::{self, Sample};
use crate::recipes::Recipe;
use crate::server::{SpawnConfig, SpawnedTransport, TransportControl};

/// Timeout for probing `PATH`, resolving a binary, or sampling memory on a host.
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
/// Timeout waiting for the remote stdio bridge to emit `LSP_READY`.
const READY_TIMEOUT: Duration = Duration::from_secs(15);
/// Timeout waiting for the remote bridge to spawn the language server process.
const SPAWN_TIMEOUT: Duration = Duration::from_secs(15);
/// Heartbeat interval sent to the remote bridge so it knows Tempest is alive.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
/// Maximum raw bytes encoded per `I:<b64>\n` stdin frame.
const STDIN_CHUNK_BYTES: usize = 12 * 1024;

/// How `Registry` resolves binaries, spawns language servers, and samples
/// memory for workspaces living on an SSH host (`ssh://<machine>/<path>`).
pub trait RemoteHost: Send + Sync + 'static {
    /// Locate the server binary on `machine` for `recipe` (no auto-install).
    fn resolve_binary(
        &self,
        machine: &str,
        remote_workspace: &str,
        recipe: &Recipe,
    ) -> Result<String, String>;

    /// Start the language server on `machine` in `remote_workspace` and return
    /// its piped stdio + lifecycle handle.
    fn spawn(
        &self,
        machine: &str,
        remote_workspace: &str,
        config: &SpawnConfig,
    ) -> Result<SpawnedTransport, String>;

    /// Sample resident memory (RSS bytes) for the given `(server_id, pid)` pairs
    /// running on `machine`.
    fn sample_memory(&self, machine: &str, pids: &[(String, u32)]) -> Vec<Sample>;
}

/// Probe the host's login-shell `PATH` alongside `herdr-core`'s current `PATH`.
const LOGIN_PATH_SCRIPT: &str = r#"
cur="$PATH"
login=$("${SHELL:-/bin/sh}" -l -c 'printf "__TEMPEST_LSP_PATH__=%s\n" "$PATH"' </dev/null 2>/dev/null | sed -n 's/^__TEMPEST_LSP_PATH__=//p' | tail -n 1)
printf '%s\n%s\n' "$login" "$cur"
"#;

/// Resolve a language server executable on the host: check
/// `<workspace>/node_modules/.bin/<binary>` first when `prefer_project = 1`,
/// then walk `PATH` looking for an executable regular file.
const RESOLVE_BINARY_SCRIPT: &str = r#"
ws="$1"
bin="$2"
proj="$3"
if [ "$proj" = "1" ] && [ -n "$ws" ] && [ -f "$ws/node_modules/.bin/$bin" ] && [ -x "$ws/node_modules/.bin/$bin" ]; then
  printf '%s\n' "$ws/node_modules/.bin/$bin"
  exit 0
fi
IFS=':'
for dir in $PATH; do
  [ -n "$dir" ] || continue
  cand="$dir/$bin"
  if [ -f "$cand" ] && [ -x "$cand" ]; then
    printf '%s\n' "$cand"
    exit 0
  fi
done
exit 1
"#;

/// Stdio bridge run inside an ephemeral unlabeled `herdr-core` terminal on the
/// remote host.
///
/// Protocol (all printable ASCII, newline-terminated):
/// - Host -> Mac:
///   - `LSP_READY:<nonce>;\n` (after putting TTY in raw mode)
///   - `LSP_PID:<pid>;\n` (after spawning the language server)
///   - `LSP_ERR:<b64_utf8>;\n` (if spawning fails)
///   - `LSP_O:<b64_bytes>;\n` (server stdout chunk)
///   - `LSP_E:<b64_bytes>;\n` (server stderr chunk)
///   - `LSP_X:<code>;\n` (server exited; empty code if ended by signal)
/// - Mac -> Host:
///   - `START:<b64_json>\n` (`{"nonce", "argv", "cwd", "env"}`)
///   - `I:<b64_bytes>\n` (bytes for server stdin)
///   - `C\n` (close server stdin)
///   - `K\n` (kill server process group and exit)
///   - `P\n` (heartbeat keepalive)
const REMOTE_LSP_BRIDGE_PYTHON: &str = r#"import base64, errno, json, os, select, selectors, signal, subprocess, sys, termios, time, tty

nonce = sys.argv[1]
MAX_IN_BUF = 64 * 1024 * 1024
MAX_CHILD_IN_QUEUE = 4 * 1024 * 1024
ORPHAN_TIMEOUT = 120.0
LEADER_EXIT_DRAIN = 0.5

try:
    tty.setraw(0)
except Exception:
    pass
try:
    attrs = termios.tcgetattr(1)
    attrs[1] &= ~termios.OPOST
    termios.tcsetattr(1, termios.TCSANOW, attrs)
except Exception:
    pass

def emit(line):
    data = (line + "\n").encode("ascii")
    view = memoryview(data)
    written = 0
    while written < len(view):
        try:
            n = os.write(1, view[written:])
            if n <= 0:
                return
            written += n
        except BlockingIOError:
            select.select([], [1], [], 1.0)
        except OSError:
            return

def emit_err(msg):
    emit("LSP_ERR:" + base64.b64encode(str(msg).encode("utf-8", "replace")).decode("ascii") + ";")

stop_flag = False
def on_signal(_signum, _frame):
    global stop_flag
    stop_flag = True

signal.signal(signal.SIGTERM, on_signal)
signal.signal(signal.SIGHUP, on_signal)
signal.signal(signal.SIGINT, on_signal)

emit(f"LSP_READY:{nonce};")

# Wait for START:<b64_json>\n over the bound channel.
in_buf = bytearray()
start_deadline = time.monotonic() + 15.0
start_payload = None
while not stop_flag:
    nl = in_buf.find(b"\n")
    if nl != -1:
        raw_line = bytes(in_buf[:nl]).strip()
        del in_buf[:nl + 1]
        if raw_line.startswith(b"START:"):
            start_payload = raw_line[6:]
            break
        if raw_line == b"K":
            sys.exit(0)
        continue
    rem = start_deadline - time.monotonic()
    if rem <= 0:
        sys.exit(0)
    r, _, _ = select.select([0], [], [], min(rem, 0.5))
    if not r:
        continue
    chunk = os.read(0, 65536)
    if not chunk:
        sys.exit(0)
    in_buf.extend(chunk)
    if len(in_buf) > MAX_IN_BUF:
        emit_err("Startup payload exceeded limit")
        sys.exit(1)

if start_payload is None:
    sys.exit(0)

try:
    cfg = json.loads(base64.b64decode(start_payload).decode("utf-8"))
    if cfg.get("nonce") != nonce:
        emit_err("Bridge nonce mismatch")
        sys.exit(1)
    argv = cfg["argv"]
    cwd = cfg.get("cwd") or None
    extra_env = cfg.get("env") or {}
except Exception as e:
    emit_err(f"Malformed start payload: {e}")
    sys.exit(1)

child_env = os.environ.copy()
for k, v in extra_env.items():
    child_env[str(k)] = str(v)

try:
    proc = subprocess.Popen(
        argv,
        cwd=cwd,
        env=child_env,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        bufsize=0,
        start_new_session=True,
    )
except Exception as e:
    emit_err(f"Failed to spawn {argv[0] if argv else 'server'}: {e}")
    sys.exit(1)

def kill_group():
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except OSError:
        if proc.poll() is None:
            try:
                proc.kill()
            except OSError:
                pass

emit(f"LSP_PID:{proc.pid};")

sel = selectors.DefaultSelector()
stdin_fd = 0
os.set_blocking(stdin_fd, False)
sel.register(stdin_fd, selectors.EVENT_READ, "host_in")

child_in_fd = proc.stdin.fileno()
child_out_fd = proc.stdout.fileno()
child_err_fd = proc.stderr.fileno()
os.set_blocking(child_in_fd, False)
os.set_blocking(child_out_fd, False)
os.set_blocking(child_err_fd, False)

sel.register(child_out_fd, selectors.EVENT_READ, "child_out")
sel.register(child_err_fd, selectors.EVENT_READ, "child_err")

child_in_open = True
child_in_registered = False
child_in_close_when_empty = False
child_in_queue = bytearray()
out_open = True
err_open = True
host_open = True
last_rx = time.monotonic()

def update_child_in_watch():
    global child_in_registered, child_in_open
    if not child_in_open:
        return
    if child_in_queue:
        if not child_in_registered:
            sel.register(child_in_fd, selectors.EVENT_WRITE, "child_in")
            child_in_registered = True
    else:
        if child_in_registered:
            try:
                sel.unregister(child_in_fd)
            except Exception:
                pass
            child_in_registered = False
        if child_in_close_when_empty:
            try:
                proc.stdin.close()
            except OSError:
                pass
            child_in_open = False

def close_child_in():
    global child_in_open, child_in_registered
    if child_in_registered:
        try:
            sel.unregister(child_in_fd)
        except Exception:
            pass
        child_in_registered = False
    if child_in_open:
        try:
            proc.stdin.close()
        except OSError:
            pass
        child_in_open = False
    child_in_queue.clear()

def process_host_lines():
    global stop_flag, child_in_close_when_empty, last_rx
    while True:
        nl = in_buf.find(b"\n")
        if nl == -1:
            break
        line = bytes(in_buf[:nl]).strip()
        del in_buf[:nl + 1]
        if not line:
            continue
        last_rx = time.monotonic()
        if line == b"P":
            continue
        elif line == b"K":
            stop_flag = True
            return
        elif line == b"C":
            child_in_close_when_empty = True
            update_child_in_watch()
        elif line.startswith(b"I:"):
            if child_in_open and not child_in_close_when_empty:
                try:
                    decoded = base64.b64decode(line[2:])
                except Exception:
                    continue
                if len(child_in_queue) + len(decoded) > MAX_CHILD_IN_QUEUE:
                    stop_flag = True
                    return
                child_in_queue.extend(decoded)
                update_child_in_watch()

try:
    process_host_lines()
    leader_exited_at = None
    while not stop_flag and (out_open or err_open):
        now = time.monotonic()
        if now - last_rx > ORPHAN_TIMEOUT:
            stop_flag = True
            break
        if proc.poll() is not None:
            if leader_exited_at is None:
                leader_exited_at = now
            elif now - leader_exited_at > LEADER_EXIT_DRAIN:
                break
        events = sel.select(timeout=0.1)
        for key, _mask in events:
            tag = key.data
            if tag == "host_in":
                try:
                    data = os.read(stdin_fd, 65536)
                except BlockingIOError:
                    continue
                except OSError:
                    data = b""
                if not data:
                    host_open = False
                    try:
                        sel.unregister(stdin_fd)
                    except Exception:
                        pass
                    stop_flag = True
                    break
                in_buf.extend(data)
                if len(in_buf) > MAX_IN_BUF:
                    stop_flag = True
                    break
                process_host_lines()
            elif tag == "child_in":
                if child_in_queue and child_in_open:
                    try:
                        n = os.write(child_in_fd, child_in_queue[:65536])
                        if n > 0:
                            del child_in_queue[:n]
                    except BlockingIOError:
                        pass
                    except OSError:
                        close_child_in()
                update_child_in_watch()
            elif tag == "child_out":
                try:
                    data = os.read(child_out_fd, 32768)
                except BlockingIOError:
                    continue
                except OSError:
                    data = b""
                if not data:
                    out_open = False
                    try:
                        sel.unregister(child_out_fd)
                    except Exception:
                        pass
                else:
                    emit("LSP_O:" + base64.b64encode(data).decode("ascii") + ";")
            elif tag == "child_err":
                try:
                    data = os.read(child_err_fd, 16384)
                except BlockingIOError:
                    continue
                except OSError:
                    data = b""
                if not data:
                    err_open = False
                    try:
                        sel.unregister(child_err_fd)
                    except Exception:
                        pass
                else:
                    emit("LSP_E:" + base64.b64encode(data).decode("ascii") + ";")
finally:
    try:
        sel.close()
    except Exception:
        pass
    close_child_in()
    kill_group()
    try:
        code = proc.wait(timeout=2.0)
    except Exception:
        code = proc.poll()
    code_str = "" if code is None or code < 0 else str(code)
    if host_open:
        emit(f"LSP_X:{code_str};")
"#;

/// Merge multiple colon-separated `PATH` strings in priority order, removing
/// empty and duplicate entries.
pub fn merge_paths(paths: &[&str]) -> String {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for path in paths {
        for entry in path.split(':').filter(|entry| !entry.is_empty()) {
            if seen.insert(entry) {
                out.push(entry);
            }
        }
    }
    out.join(":")
}

/// Remove ANSI CSI sequences (`\x1b[...<@..~>`) and CR/LF from a framed bridge
/// header/token so `herdr-core`'s initial repaint cannot obscure `LSP_READY:`.
fn strip_ansi_and_newlines(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else if c != '\r' && c != '\n' {
            out.push(c);
        }
    }
    out
}

fn next_nonce() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("t3lsp-{pid}-{seq}-{nanos:x}")
}

/// `Read` adapter over a channel of byte chunks emitted by the remote bridge.
struct ChannelReader {
    rx: mpsc::Receiver<Vec<u8>>,
    buf: VecDeque<u8>,
}

impl ChannelReader {
    fn new(rx: mpsc::Receiver<Vec<u8>>) -> Self {
        Self { rx, buf: VecDeque::new() }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        while self.buf.is_empty() {
            match self.rx.recv() {
                Ok(chunk) if !chunk.is_empty() => self.buf.extend(chunk),
                Ok(_) => continue,
                Err(_) => return Ok(0),
            }
        }
        let n = out.len().min(self.buf.len());
        for slot in &mut out[..n] {
            *slot = self.buf.pop_front().unwrap();
        }
        Ok(n)
    }
}

/// Shared state between `BridgeSink`, `RemoteStdin`, `RemoteControl`, and the
/// keepalive thread.
struct BridgeState {
    client: HcClient,
    terminal_address: String,
    attachment: Mutex<Option<Attachment>>,
    pid: Mutex<Option<u32>>,
    exit_code: Mutex<Option<Option<i32>>>,
    stopped: AtomicBool,
    stop_signal: (Mutex<bool>, Condvar),
}

impl BridgeState {
    fn mark_exited(&self, code: Option<i32>) {
        *self.pid.lock().unwrap() = None;
        let mut exit = self.exit_code.lock().unwrap();
        if exit.is_none() {
            *exit = Some(code);
        }
        self.wake_heartbeat();
    }

    fn wake_heartbeat(&self) {
        self.stopped.store(true, Ordering::Release);
        let (lock, cvar) = &self.stop_signal;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }

    fn write_raw(&self, bytes: &[u8]) -> io::Result<()> {
        let guard = self.attachment.lock().unwrap();
        let Some(att) = guard.as_ref() else {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "remote bridge closed"));
        };
        att.write_checked(bytes).map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, e))
    }

    fn kill(&self) {
        self.mark_exited(None);
        if let Some(att) = self.attachment.lock().unwrap().take() {
            let _ = att.write_checked(b"K\n");
            att.detach();
        }
        // Best-effort hard kill via herdr-core in case the remote bridge was
        // wedged or stopped reading stdin; run off-thread so `kill_all` never
        // blocks waiting on an unreachable host.
        let client = self.client.clone();
        let address = self.terminal_address.clone();
        let _ = std::thread::Builder::new().name("lsp-remote-kill".into()).spawn(move || {
            let _ = client.kill(&address);
        });
    }
}

struct RemoteStdin {
    state: Arc<BridgeState>,
}

impl Write for RemoteStdin {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        for chunk in buf.chunks(STDIN_CHUNK_BYTES) {
            let mut frame = String::with_capacity(3 + chunk.len() * 4 / 3 + 4);
            frame.push_str("I:");
            BASE64.encode_string(chunk, &mut frame);
            frame.push('\n');
            self.state.write_raw(frame.as_bytes())?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for RemoteStdin {
    fn drop(&mut self) {
        let _ = self.state.write_raw(b"C\n");
    }
}

struct RemoteControl {
    state: Arc<BridgeState>,
}

impl TransportControl for RemoteControl {
    fn pid(&self) -> Option<u32> {
        *self.state.pid.lock().unwrap()
    }

    fn try_wait(&self) -> Option<Option<i32>> {
        *self.state.exit_code.lock().unwrap()
    }

    fn kill(&self) {
        self.state.kill();
    }
}

impl Drop for RemoteControl {
    fn drop(&mut self) {
        self.state.wake_heartbeat();
    }
}

enum HandshakeEvent {
    Ready(String),
    Pid,
    Error(String),
    Closed,
}

struct BridgeSink {
    buf: Vec<u8>,
    ready_seen: bool,
    handshake_tx: Option<mpsc::Sender<HandshakeEvent>>,
    stdout_tx: Option<mpsc::Sender<Vec<u8>>>,
    stderr_tx: Option<mpsc::Sender<Vec<u8>>>,
    state: Arc<BridgeState>,
}

impl BridgeSink {
    fn handle_frame(&mut self, raw: &[u8]) {
        let text = String::from_utf8_lossy(raw);
        let clean = strip_ansi_and_newlines(&text);
        let Some(pos) = clean.find("LSP_") else {
            return;
        };
        let frame = &clean[pos..];
        if let Some(rest) = frame.strip_prefix("LSP_READY:") {
            if !self.ready_seen {
                self.ready_seen = true;
                if let Some(tx) = &self.handshake_tx {
                    let _ = tx.send(HandshakeEvent::Ready(rest.trim().to_owned()));
                }
            }
        } else if let Some(rest) = frame.strip_prefix("LSP_PID:") {
            if let Ok(pid) = rest.trim().parse::<u32>() {
                *self.state.pid.lock().unwrap() = Some(pid);
                if let Some(tx) = self.handshake_tx.take() {
                    let _ = tx.send(HandshakeEvent::Pid);
                }
            }
        } else if let Some(rest) = frame.strip_prefix("LSP_ERR:") {
            let msg = BASE64
                .decode(rest.trim())
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .unwrap_or_else(|| "Remote language server failed to start".to_owned());
            if let Some(tx) = self.handshake_tx.take() {
                let _ = tx.send(HandshakeEvent::Error(msg));
            }
        } else if let Some(rest) = frame.strip_prefix("LSP_O:") {
            if let Ok(bytes) = BASE64.decode(rest.trim())
                && let Some(tx) = &self.stdout_tx
            {
                let _ = tx.send(bytes);
            }
        } else if let Some(rest) = frame.strip_prefix("LSP_E:") {
            if let Ok(bytes) = BASE64.decode(rest.trim())
                && let Some(tx) = &self.stderr_tx
            {
                let _ = tx.send(bytes);
            }
        } else if let Some(rest) = frame.strip_prefix("LSP_X:") {
            let code = rest.trim().parse::<i32>().ok();
            self.state.mark_exited(code);
            self.stdout_tx = None;
            self.stderr_tx = None;
            if let Some(tx) = self.handshake_tx.take() {
                let _ = tx.send(HandshakeEvent::Closed);
            }
        }
    }

    fn drain_frames(&mut self) {
        while let Some(semi) = self.buf.iter().position(|&b| b == b';') {
            let frame: Vec<u8> = self.buf.drain(..=semi).collect();
            self.handle_frame(&frame[..frame.len() - 1]);
        }
    }
}

impl AttachSink for BridgeSink {
    fn data(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
        self.drain_frames();
    }

    fn closed(&mut self, _reason: Value) {
        self.drain_frames();
        self.state.mark_exited(None);
        self.stdout_tx = None;
        self.stderr_tx = None;
        if let Some(tx) = self.handshake_tx.take() {
            let _ = tx.send(HandshakeEvent::Closed);
        }
    }
}

/// Runs language servers on SSH hosts reached through `herdr-core`.
pub struct HcRemoteHost {
    client: RwLock<HcClient>,
    login_paths: parking_lot::Mutex<HashMap<String, String>>,
    extra_path: Option<String>,
}

impl HcRemoteHost {
    pub fn new(client: HcClient) -> Self {
        Self {
            client: RwLock::new(client.posix_only()),
            login_paths: parking_lot::Mutex::new(HashMap::new()),
            extra_path: None,
        }
    }

    /// Prepend an additional `PATH` segment when resolving binaries and
    /// spawning servers on remote hosts (used by tests to expose the stand-in
    /// language server).
    pub fn with_extra_path(mut self, path: impl Into<String>) -> Self {
        self.extra_path = Some(path.into());
        self
    }

    /// Replace the `HcClient` after a local `herdr-core` reconnect.
    pub fn rebind_client(&self, client: HcClient) {
        *self.client.write() = client.posix_only();
        self.login_paths.lock().clear();
    }

    fn client(&self) -> HcClient {
        self.client.read().clone()
    }

    /// Resolve and cache the host's login-shell `PATH` merged with
    /// `herdr-core`'s own `PATH` (and any configured `extra_path`).
    fn resolve_login_path(&self, machine: &str) -> String {
        if let Some(cached) = self.login_paths.lock().get(machine).cloned() {
            return cached;
        }
        let client = self.client();
        let probed = client
            .exec_argv(
                Some(machine),
                &["/bin/sh", "-c", LOGIN_PATH_SCRIPT],
                None,
                &BTreeMap::new(),
                None,
                PROBE_TIMEOUT,
            )
            .ok()
            .filter(|out| out.succeeded())
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned());
        let probed_ok = probed.is_some();
        let probed_text = probed.unwrap_or_default();
        let mut lines = probed_text.lines();
        let login = lines.next().unwrap_or_default().trim();
        let current = lines.next().unwrap_or_default().trim();
        let mut parts: Vec<&str> = Vec::new();
        if let Some(extra) = self.extra_path.as_deref() {
            parts.push(extra);
        }
        if !login.is_empty() {
            parts.push(login);
        }
        if !current.is_empty() {
            parts.push(current);
        }
        let merged = merge_paths(&parts);
        if probed_ok && !merged.is_empty() {
            self.login_paths.lock().insert(machine.to_owned(), merged.clone());
        }
        merged
    }
}

impl RemoteHost for HcRemoteHost {
    fn resolve_binary(
        &self,
        machine: &str,
        remote_workspace: &str,
        recipe: &Recipe,
    ) -> Result<String, String> {
        let binary = recipe.host_binary();
        let search_path = self.resolve_login_path(machine);
        let mut env = BTreeMap::new();
        if !search_path.is_empty() {
            env.insert("PATH".to_owned(), search_path);
        }
        let prefer_project = if recipe.prefer_project_node_modules() { "1" } else { "0" };
        let output = self
            .client()
            .exec_argv(
                Some(machine),
                &[
                    "/bin/sh",
                    "-c",
                    RESOLVE_BINARY_SCRIPT,
                    "_",
                    remote_workspace,
                    binary,
                    prefer_project,
                ],
                Some(remote_workspace),
                &env,
                None,
                PROBE_TIMEOUT,
            )
            .map_err(|err| format!("Could not reach {machine} to start {}: {err}", recipe.name))?;
        let found = output.text();
        if output.succeeded() && !found.is_empty() {
            return Ok(found);
        }
        Err(format!(
            "{} ({binary}) is not installed on {machine}. Automatic LSP installation is disabled on SSH hosts; install it on the host and restart.",
            recipe.name
        ))
    }

    fn spawn(
        &self,
        machine: &str,
        remote_workspace: &str,
        config: &SpawnConfig,
    ) -> Result<SpawnedTransport, String> {
        if config.command.is_empty() {
            return Err(format!("Failed to spawn {} on {machine}: no command", config.name));
        }
        let client = self.client();
        let search_path = self.resolve_login_path(machine);
        let nonce = next_nonce();
        let mut bridge_env = BTreeMap::new();
        if !search_path.is_empty() {
            bridge_env.insert("PATH".to_owned(), search_path.clone());
        }
        let terminal = client
            .run_ephemeral(RunParams {
                argv: vec![
                    "python3".to_owned(),
                    "-u".to_owned(),
                    "-c".to_owned(),
                    REMOTE_LSP_BRIDGE_PYTHON.to_owned(),
                    nonce.clone(),
                ],
                cwd: Some(remote_workspace.to_owned()),
                env: bridge_env,
                labels: BTreeMap::new(),
                cols: 200,
                rows: 24,
                on: Some(machine.to_owned()),
            })
            .map_err(|err| {
                format!(
                    "Failed to start {} on {machine}: {err} (python3 is required on the host for language servers)",
                    config.name
                )
            })?;

        let (handshake_tx, handshake_rx) = mpsc::channel();
        let (stdout_tx, stdout_rx) = mpsc::channel();
        let (stderr_tx, stderr_rx) = mpsc::channel();

        let state = Arc::new(BridgeState {
            client: client.clone(),
            terminal_address: terminal.address.clone(),
            attachment: Mutex::new(None),
            pid: Mutex::new(None),
            exit_code: Mutex::new(None),
            stopped: AtomicBool::new(false),
            stop_signal: (Mutex::new(false), Condvar::new()),
        });

        let sink = BridgeSink {
            buf: Vec::new(),
            ready_seen: false,
            handshake_tx: Some(handshake_tx),
            stdout_tx: Some(stdout_tx),
            stderr_tx: Some(stderr_tx),
            state: state.clone(),
        };

        let (attachment, _bound) =
            match client.attach_checked(&terminal.address, 200, 24, 50, false, Box::new(sink)) {
                Ok(pair) => pair,
                Err(err) => {
                    let _ = client.kill(&terminal.address);
                    return Err(format!(
                        "Failed to attach to {} bridge on {machine}: {err}",
                        config.name
                    ));
                }
            };
        *state.attachment.lock().unwrap() = Some(attachment);

        // 1. Wait for LSP_READY:<nonce>;
        match handshake_rx.recv_timeout(READY_TIMEOUT) {
            Ok(HandshakeEvent::Ready(seen)) if seen == nonce => {}
            Ok(HandshakeEvent::Ready(_)) => {
                state.kill();
                return Err(format!("{} bridge on {machine} returned wrong nonce", config.name));
            }
            Ok(HandshakeEvent::Error(msg)) => {
                state.kill();
                return Err(msg);
            }
            Ok(HandshakeEvent::Closed) => {
                state.kill();
                return Err(format!(
                    "Failed to start {} on {machine}: python3 is required on the host to run language servers.",
                    config.name
                ));
            }
            Ok(HandshakeEvent::Pid) | Err(_) => {
                state.kill();
                return Err(format!("Timed out waiting for {} bridge on {machine}", config.name));
            }
        }

        // 2. Send START:<b64_json>\n with server argv, cwd, and env.
        let mut env = config.env.clone();
        if !search_path.is_empty() && !env.contains_key("PATH") {
            env.insert("PATH".to_owned(), search_path);
        }
        let payload = json!({
            "nonce": nonce,
            "argv": config.command,
            "cwd": remote_workspace,
            "env": env,
        });
        let start_line = format!("START:{}\n", BASE64.encode(payload.to_string().as_bytes()));
        if let Err(err) = state.write_raw(start_line.as_bytes()) {
            state.kill();
            return Err(format!(
                "Failed to send start command for {} on {machine}: {err}",
                config.name
            ));
        }

        // 3. Wait for LSP_PID:<pid>; (or LSP_ERR:<msg>;).
        match handshake_rx.recv_timeout(SPAWN_TIMEOUT) {
            Ok(HandshakeEvent::Pid) => {}
            Ok(HandshakeEvent::Error(msg)) => {
                state.kill();
                return Err(msg);
            }
            Ok(HandshakeEvent::Closed) => {
                state.kill();
                return Err(format!("{} exited while starting on {machine}", config.name));
            }
            Ok(HandshakeEvent::Ready(_)) | Err(_) => {
                state.kill();
                return Err(format!("Timed out starting {} on {machine}", config.name));
            }
        }

        // Keepalive thread so the remote bridge knows Tempest is still alive
        // and reaps the remote server if Tempest is killed abruptly.
        let hb_state = state.clone();
        let _ = std::thread::Builder::new().name("lsp-remote-hb".into()).spawn(move || {
            let (lock, cvar) = &hb_state.stop_signal;
            let mut stopped = lock.lock().unwrap();
            while !*stopped && !hb_state.stopped.load(Ordering::Acquire) {
                let (next, _) = cvar.wait_timeout(stopped, HEARTBEAT_INTERVAL).unwrap();
                stopped = next;
                if *stopped || hb_state.stopped.load(Ordering::Acquire) {
                    break;
                }
                if hb_state.write_raw(b"P\n").is_err() {
                    break;
                }
            }
        });

        Ok(SpawnedTransport {
            stdin: Box::new(RemoteStdin { state: state.clone() }),
            stdout: Box::new(ChannelReader::new(stdout_rx)),
            stderr: Some(Box::new(ChannelReader::new(stderr_rx))),
            control: Arc::new(RemoteControl { state }),
        })
    }

    fn sample_memory(&self, machine: &str, pids: &[(String, u32)]) -> Vec<Sample> {
        if pids.is_empty() {
            return Vec::new();
        }
        let list: String =
            pids.iter().map(|(_, pid)| pid.to_string()).collect::<Vec<_>>().join(",");
        let rss = self
            .client()
            .exec_argv(
                Some(machine),
                &["ps", "-o", "pid=,rss=", "-p", &list],
                None,
                &BTreeMap::new(),
                None,
                PROBE_TIMEOUT,
            )
            .ok()
            .map(|output| memory::parse_ps(&String::from_utf8_lossy(&output.stdout)))
            .unwrap_or_default();
        pids.iter()
            .map(|(server_id, pid)| Sample {
                server_id: server_id.clone(),
                rss_bytes: rss.get(pid).copied(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_paths_deduplicates_in_priority_order() {
        assert_eq!(
            merge_paths(&["/custom/bin", "/usr/local/bin:/usr/bin:/custom/bin", "/usr/bin:/bin"]),
            "/custom/bin:/usr/local/bin:/usr/bin:/bin"
        );
        assert_eq!(merge_paths(&["", "::/a::"]), "/a");
    }

    #[test]
    fn strip_ansi_removes_csi_and_line_endings() {
        assert_eq!(
            strip_ansi_and_newlines("\x1b[2J\x1b[H\r\nLSP_READY:abc123\r\n"),
            "LSP_READY:abc123"
        );
    }
}
