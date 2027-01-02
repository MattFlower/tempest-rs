//! Agent control, carried out against herdr-core.
//!
//! There is no server behind this. herdr-core hosts the terminals, keeps
//! each one's status, and knows how to type into one without trampling a
//! person's unsent draft, so whoever wants something done (the `tempest`
//! command line, the MCP tools) does it here, in its own process. It
//! works whether or not the app is open; the app follows herdr-core's
//! events and shows what changed.
//!
//! An agent's id is the terminal id on its tab, which is also what
//! `TEMPEST_AGENT_ID` holds inside it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempest_core::agents::{
    AgentCommand, AgentLauncher, CHANGE_REVIEW_ENV, HOST_AGENT_ARGS_ENV, HOST_FOLDER_ENV,
    HOST_MACHINE_ENV, HostAgentArgs, LaunchParams, MCP_TOOLS_ENV, probe_codex_hook_trust,
    terminal_context_env,
};
use tempest_core::archive_request::{
    self, ArchiveAnswer, ArchiveRequest, ArchiveVerdict, BusyTab, REPORT_LIFETIME, from_label,
    to_label,
};
use tempest_core::companion::store::base64_encode;
use tempest_core::config::{
    AppConfig, AutomaticHosts, AutomaticHostsMode, ChangeReviewMode, McpToolConfig, PathResolver,
    Paths, ResolveError,
};
use tempest_core::fan_out::{
    FanOutContestant, FanOutError, FanOutRun, FanOutStore, plan_run, reserve_agent_slots,
};
use tempest_core::host_helpers::format_remote_show_label;
use tempest_core::hosts;
use tempest_core::issue::one_line;
use tempest_core::placement::{BusyHere, Placed, Placement, Want};
use tempest_core::redact::{SharedSecrets, without_secrets_in_name};
use tempest_core::secrets::MacKeychain;
use tempest_core::types::VcsType;
use tempest_core::worktree::{SourceRepo, StartOnHost, Worktree, WorktreeManager};
use tempest_core::worktree_titles::{TitleOutcome, TitleSource};
use tempest_hc::{AttachSink, HcClient, HcError, HcTerminal, RunParams, labels};

use crate::text::{
    Sender, launch_prompt_with_header, message_with_header, sanitize_message, tail_lines,
};
use crate::time::{iso8601, now_ms};
use crate::types::{
    ActivityCapabilities, ActivityLabel, AgentInfo, AgentKind, AgentMessagesResult,
    ArchiveWorktreeResult, ControlError, CreateWorktreeParams, CreateWorktreeResult, Delivery,
    ExitCode, FanOutParams, InboxMessage, InboxStatus, IncomingMessage, LaunchAgentParams,
    LaunchAgentResult, ReadOutputResult, RepoInfo, SendMessageParams, SendMessageResult,
    SetWorktreeTitleResult, WaitResult, WaitStatus, WaitTarget, WhoamiResult, WorktreeInfo,
};
use crate::{inbox, resolve};

/// The size a terminal starts at, before any tab shows it.
const COLS: u16 = 120;
const ROWS: u16 = 36;
/// Runs inside an ephemeral, unlabeled helper terminal on the remote host
/// (`argv` contains ONLY this fixed script and a random nonce — ZERO review
/// bytes!). Connects locally to that host's own `herdr-core` via `hc connect`,
/// announces `READY:<core.id>:<nonce>;`, and waits for the Mac to verify the
/// bound channel's `core.id` before releasing
/// `SEND:<b64_meta_json>:<b64_text>\n` over that bound channel.
///
/// For single-line messages, issues `terminal.send` directly (preserving
/// `draft_wait` and `blocked`). For multi-line messages, verifies every path
/// component from `/` through canonical `$HOME` and `.local/share/tempest/messages`
/// via `O_DIRECTORY | O_NOFOLLOW` (refusing symlinks, foreign owners, or
/// group/world-writable directories), writes the exact text to a private `0600`
/// file, and submits a guaranteed single-line pointer via `terminal.send` so
/// newlines can never trigger early submit even if bracketed paste is off or
/// drops during `draft_wait`. Unlinks the staged file on pre-dispatch errors or
/// definite `terminal.send` refusals, and preserves it on ambiguous post-dispatch
/// disconnects/timeouts so an agent that received the pointer can still read it.
///
/// Self-expires in 5 s if never attached (`rm: true`), and exits immediately on
/// `ABORT` over its bound stdin channel — so the Mac never has to call `hc.kill`
/// by mutable `alias/tN` address.
///
/// `ABORT` also withdraws a message that still waits for a person's draft: the
/// helper kills its `hc connect`, and this host's core (from 0.1.20; `READY`
/// says which runs) then never types it. The helper answers `withdrawn`, or
/// with the core's own answer if that came first. Nothing tells the helper
/// that the Mac is gone, so with `quiet_limit` in the metadata it withdraws
/// the message as well after that many seconds without a word (`KEEP`).
const REMOTE_HANDSHAKE_SEND_PYTHON: &str = r#"import base64, errno, json, os, re, select, shutil, stat, subprocess, sys, time, tty, uuid

nonce = sys.argv[1]
MAX_WIRE_BYTES = 4 * 1024 * 1024
MAX_MSG_BYTES = 2 * 1024 * 1024

def emit(line):
    os.write(1, (line + "\r\n").encode("utf-8"))

try:
    tty.setraw(0)
except Exception:
    pass

hc = shutil.which("hc")
if not hc:
    for cand in (
        os.path.expanduser("~/.local/bin/hc"),
        "/opt/homebrew/bin/hc",
        "/usr/local/bin/hc",
    ):
        if os.path.isfile(cand) and os.access(cand, os.X_OK):
            hc = cand
            break
if not hc:
    emit("ACK:ERR:remote_send_failed:hc binary not found;")
    sys.exit(0)

env = os.environ.copy()
env.pop("HC_TERMINAL_SOCKET", None)

O_DIR = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0) | getattr(os, "O_CLOEXEC", 0)
O_NOF = getattr(os, "O_NOFOLLOW", 0)
O_CLO = getattr(os, "O_CLOEXEC", 0)
MSG_FILE_RE = re.compile(r"^[0-9]+-[0-9a-f]{32}\.md$")
MAX_MSG_AGE_MS = 24 * 60 * 60 * 1000
MAX_MSG_FILES = 50

def check_dir_mode(st, uid, label, allow_root_sticky):
    if not stat.S_ISDIR(st.st_mode):
        raise ValueError(f"{label} is not a directory")
    if allow_root_sticky:
        if st.st_uid not in (0, uid):
            raise PermissionError(f"{label} is owned by another user")
        if (st.st_mode & 0o022) != 0 and not ((st.st_mode & stat.S_ISVTX) != 0 and st.st_uid == 0):
            raise PermissionError(f"{label} is group- or world-writable")
    else:
        if st.st_uid != uid:
            raise PermissionError(f"{label} is owned by another user")
        if (st.st_mode & 0o022) != 0:
            raise PermissionError(f"{label} is group- or world-writable")

def open_private_messages_dir():
    home = os.environ.get("HOME") or os.path.expanduser("~")
    if (
        not home
        or not os.path.isabs(home)
        or any(ord(c) < 0x20 or ord(c) == 0x7F for c in home)
    ):
        raise ValueError("host HOME path is missing or contains unsafe characters")
    real_home = os.path.realpath(home)
    if (
        not real_home
        or not os.path.isabs(real_home)
        or any(ord(c) < 0x20 or ord(c) == 0x7F for c in real_home)
    ):
        raise ValueError("resolved host HOME path is unsafe")
    uid = os.geteuid()
    cur = os.open("/", O_DIR)
    try:
        home_parts = [p for p in real_home.split("/") if p]
        if not home_parts:
            check_dir_mode(os.fstat(cur), uid, "/", False)
        else:
            check_dir_mode(os.fstat(cur), uid, "/", True)
            for idx, part in enumerate(home_parts):
                nxt = os.open(part, O_DIR | O_NOF, dir_fd=cur)
                try:
                    is_home_leaf = idx == len(home_parts) - 1
                    check_dir_mode(os.fstat(nxt), uid, part, not is_home_leaf)
                except Exception:
                    os.close(nxt)
                    raise
                os.close(cur)
                cur = nxt
        for part in (".local", "share", "tempest", "messages"):
            try:
                nxt = os.open(part, O_DIR | O_NOF, dir_fd=cur)
            except OSError as e:
                if e.errno != errno.ENOENT:
                    raise
                try:
                    os.mkdir(part, 0o700, dir_fd=cur)
                except FileExistsError:
                    pass
                nxt = os.open(part, O_DIR | O_NOF, dir_fd=cur)
            try:
                st = os.fstat(nxt)
                check_dir_mode(st, uid, part, False)
                if part == "messages" and (st.st_mode & 0o077) != 0:
                    os.fchmod(nxt, 0o700)
            except Exception:
                os.close(nxt)
                raise
            os.close(cur)
            cur = nxt
        base = real_home.rstrip("/") or "/"
        msg_dir = ("" if base == "/" else base) + "/.local/share/tempest/messages"
        return cur, msg_dir
    except Exception:
        os.close(cur)
        raise

def prune_messages_dir(dir_fd, keep_name):
    now_ms = int(time.time() * 1000)
    kept = []
    try:
        names = os.listdir(dir_fd)
    except OSError:
        return
    for name in names:
        if name == keep_name or not MSG_FILE_RE.match(name):
            continue
        try:
            st = os.lstat(name, dir_fd=dir_fd)
        except OSError:
            continue
        if not stat.S_ISREG(st.st_mode):
            continue
        try:
            created_ms = int(name.split("-", 1)[0])
        except ValueError:
            created_ms = int(st.st_mtime * 1000)
        if now_ms - created_ms > MAX_MSG_AGE_MS:
            try:
                os.unlink(name, dir_fd=dir_fd)
            except OSError:
                pass
            continue
        kept.append((created_ms, name))
    limit = MAX_MSG_FILES - 1
    if len(kept) > limit:
        kept.sort(reverse=True)
        for _, old_name in kept[limit:]:
            try:
                os.unlink(old_name, dir_fd=dir_fd)
            except OSError:
                pass

def write_private_message(dir_fd, text_bytes):
    now_ms = int(time.time() * 1000)
    fname = f"{now_ms}-{uuid.uuid4().hex}.md"
    fd = os.open(
        fname,
        os.O_WRONLY | os.O_CREAT | os.O_EXCL | O_NOF | O_CLO,
        0o600,
        dir_fd=dir_fd,
    )
    try:
        view = memoryview(text_bytes)
        written = 0
        while written < len(view):
            n = os.write(fd, view[written:])
            if n <= 0:
                raise OSError("short write")
            written += n
        os.fsync(fd)
    except Exception:
        os.close(fd)
        try:
            os.unlink(fname, dir_fd=dir_fd)
        except OSError:
            pass
        raise
    os.close(fd)
    return fname

def format_pointer_line(msg_path):
    if any(ord(c) < 0x20 or ord(c) == 0x7F for c in msg_path):
        raise ValueError("message path contains control characters")
    quoted = json.dumps(msg_path) if any(c in " \t'\"`" for c in msg_path) else msg_path
    return f"Please read and follow the instructions in {quoted}"

def reported_state(term):
    status_obj = term.get("status")
    own = status_obj.get("state") if isinstance(status_obj, dict) else None
    own_ms = term.get("status_ms") or 0
    labels = term.get("labels") or {}
    raw_lbl = labels.get("tempest.status") or ""
    lbl_state = raw_lbl.split(":", 1)[0] if raw_lbl else ""
    try:
        lbl_at = int(labels.get("tempest.status-at") or "0")
    except ValueError:
        lbl_at = 0
    if lbl_state and (own is None or lbl_at > own_ms):
        return lbl_state
    return own

def start_hc():
    return subprocess.Popen(
        [hc, "connect"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        bufsize=0,
        env=env,
    )

def rpc_line(proc, req_id, method, params):
    msg = json.dumps({"jsonrpc": "2.0", "id": req_id, "method": method, "params": params}) + "\n"
    proc.stdin.write(msg.encode("utf-8"))
    proc.stdin.flush()
    line = proc.stdout.readline()
    if not line:
        raise RuntimeError("hc connect closed unexpectedly")
    return json.loads(line.decode("utf-8"))

send_proc = start_hc()
msg_dir_fd = None
msg_fname = None
dispatched = False

def cleanup_written():
    global msg_fname
    if msg_dir_fd is not None and msg_fname is not None:
        try:
            os.unlink(msg_fname, dir_fd=msg_dir_fd)
        except OSError:
            pass
        msg_fname = None

def read_line_bounded(in_buf, initial_timeout, active_timeout, max_bytes):
    deadline = time.monotonic() + initial_timeout
    extended = False
    while True:
        nl = in_buf.find(b"\n")
        if nl != -1:
            line = bytes(in_buf[:nl]).strip()
            del in_buf[:nl + 1]
            return line
        rem = deadline - time.monotonic()
        if rem <= 0:
            return None
        r, _, _ = select.select([0], [], [], rem)
        if not r:
            return None
        chunk = os.read(0, 65536)
        if not chunk:
            return None
        if not extended:
            deadline = time.monotonic() + active_timeout
            extended = True
        in_buf.extend(chunk)
        if len(in_buf) > max_bytes:
            raise OverflowError("message exceeds maximum size")

try:
    hello = rpc_line(send_proc, 1, "hello", {"version": "0.1.0"})
    if "error" in hello:
        emit("ACK:ERR:remote_send_failed:hello failed;")
        sys.exit(0)
    core_id = (hello.get("result") or {}).get("core", {}).get("id") or ""
    # Not to be repaired: one that is not clearly a version is none.
    version = str((hello.get("result") or {}).get("version") or "")
    if not re.fullmatch(r"[0-9A-Za-z.+-]{1,64}", version):
        version = ""
    emit(f"READY:{core_id}:{nonce}:{version};")

    # Phase 1: receive metadata ONLY (`VERIFY:<b64_meta>\n`) — ZERO body bytes —
    # and prove both `core_id` and the exact live target terminal identity on
    # this bound core before signaling `VERIFIED:;`.
    in_buf = bytearray()
    try:
        line1 = read_line_bounded(in_buf, 5.0, 10.0, 64 * 1024)
    except OverflowError:
        emit("ACK:ERR:invalid_request:metadata exceeds maximum size;")
        sys.exit(0)
    if not line1 or not line1.startswith(b"VERIFY:"):
        sys.exit(0)
    payload = json.loads(base64.b64decode(line1[7:]).decode("utf-8"))

    expected_core_id = payload.get("expected_core_id") or ""
    short_addr = payload["short_addr"]
    expected_terminal_id = payload["target_id"]
    expected_worktree = payload.get("expected_worktree")
    expected_kind = payload.get("expected_kind")
    expected_instance = payload.get("expected_instance")
    expected_created_ms = payload.get("expected_created_ms")
    sender_id = payload.get("sender_id")
    sender_label_key = payload.get("sender_label_key") or ""
    label_only = bool(payload.get("label_only", False))
    force = bool(payload.get("force", False))
    quiet_limit = payload.get("quiet_limit")

    if not expected_core_id or core_id != expected_core_id:
        emit("ACK:ERR:target_changed:remote core id mismatch;")
        sys.exit(0)

    got = rpc_line(send_proc, 2, "terminal.get", {"terminal": short_addr})
    if "error" in got:
        kind = (got["error"].get("data") or {}).get("kind")
        code = "agent_not_running" if kind in ("not_found", "finished") else "remote_send_failed"
        emit(f"ACK:ERR:{code}:terminal.get failed;")
        sys.exit(0)
    term = got.get("result") or {}
    if term.get("state") != "live":
        emit("ACK:ERR:agent_not_running:terminal is not live;")
        sys.exit(0)
    labels = term.get("labels") or {}
    if (
        term.get("address") != short_addr
        or labels.get("tempest") != "1"
        or labels.get("tempest.terminal") != expected_terminal_id
        or (expected_worktree is not None and labels.get("tempest.workspace") != expected_worktree)
        or (expected_kind is not None and labels.get("tempest.kind") != expected_kind)
        or (expected_instance is not None and labels.get("tempest.instance") != expected_instance)
        or (expected_created_ms is not None and term.get("created_ms") != expected_created_ms)
    ):
        emit("ACK:ERR:target_changed:remote terminal identity mismatch;")
        sys.exit(0)

    if label_only:
        if sender_id and sender_label_key:
            try:
                rpc_line(
                    send_proc,
                    4,
                    "terminal.label",
                    {"terminal": short_addr, "labels": {sender_label_key: sender_id}},
                )
            except Exception:
                pass
        emit("ACK:OK;")
        sys.exit(0)

    if not force and reported_state(term) == "blocked":
        emit("ACK:ERR:agent_needs_input:blocked;")
        sys.exit(0)

    emit("VERIFIED:;")

    # Phase 2: ONLY AFTER both core and live target terminal identity are
    # proven on this bound channel, receive `BODY:<b64_text>\n`.
    try:
        line2 = read_line_bounded(in_buf, 10.0, 15.0, MAX_WIRE_BYTES)
    except OverflowError:
        emit("ACK:ERR:invalid_request:message exceeds maximum size;")
        sys.exit(0)
    if not line2 or not line2.startswith(b"BODY:"):
        sys.exit(0)
    heard = time.monotonic()
    text_bytes = base64.b64decode(line2[5:])
    if len(text_bytes) > MAX_MSG_BYTES:
        emit("ACK:ERR:invalid_request:message exceeds maximum size;")
        sys.exit(0)
    text = text_bytes.decode("utf-8")

    if ("\n" in text) or ("\r" in text):
        try:
            msg_dir_fd, msg_dir = open_private_messages_dir()
            msg_fname = write_private_message(msg_dir_fd, text_bytes)
            send_text = format_pointer_line(f"{msg_dir}/{msg_fname}")
        except Exception as e:
            cleanup_written()
            msg = str(e).replace(";", " ").replace("\n", " ")
            emit(f"ACK:ERR:multiline_unsafe:could not stage private message file on host ({msg});")
            sys.exit(0)
    else:
        send_text = text

    if ("\n" in send_text) or ("\r" in send_text):
        cleanup_written()
        emit("ACK:ERR:multiline_unsafe:refusing to send raw newlines to remote terminal;")
        sys.exit(0)

    def answered(line):
        global msg_fname
        sent = json.loads(line.decode("utf-8"))
        if "error" in sent:
            cleanup_written()
            kind = (sent["error"].get("data") or {}).get("kind")
            if kind == "blocked":
                emit("ACK:ERR:agent_needs_input:blocked;")
            elif kind in ("not_found", "finished"):
                emit("ACK:ERR:agent_not_running:not running;")
            else:
                msg = str(sent["error"].get("message", "send failed")).replace(";", " ").replace("\n", " ")
                emit(f"ACK:ERR:remote_send_failed:{msg};")
        else:
            if sender_id and sender_label_key:
                try:
                    rpc_line(
                        send_proc,
                        4,
                        "terminal.label",
                        {"terminal": short_addr, "labels": {sender_label_key: sender_id}},
                    )
                except Exception:
                    pass
            if msg_dir_fd is not None and msg_fname is not None:
                prune_messages_dir(msg_dir_fd, msg_fname)
                msg_fname = None
            emit("ACK:OK;")
        sys.exit(0)

    # What the Mac says from here on. It may have come with the body's end, and
    # in pieces.
    ctrl = in_buf

    def told_to_stop():
        global heard
        chunk = os.read(0, 4096)
        heard = time.monotonic()
        ctrl.extend(chunk)
        stop = not chunk or b"ABORT" in ctrl
        del ctrl[:-8]
        return stop

    stop = b"ABORT" in ctrl or (select.select([0], [], [], 0)[0] and told_to_stop())
    # Putting the message in a file may have taken long.
    if stop or (quiet_limit is not None and time.monotonic() - heard >= quiet_limit):
        cleanup_written()
        emit("ACK:ERR:withdrawn:;")
        sys.exit(0)

    # Issue real `terminal.send` on `send_proc` (preserving `draft_wait` and
    # `blocked`) while also watching stdin (fd 0) for bound-channel `ABORT`.
    # Once `terminal.send` has been written to `send_proc`, only a definite
    # JSON-RPC refusal may unlink the staged file; ambiguous timeouts, EOFs, or
    # aborts keep the staged file so a delivered pointer stays readable.
    send_msg = json.dumps({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "terminal.send",
        "params": {"terminal": short_addr, "text": send_text, "force": force},
    }) + "\n"
    dispatched = True
    send_proc.stdin.write(send_msg.encode("utf-8"))
    send_proc.stdin.flush()

    send_fd = send_proc.stdout.fileno()
    send_buf = bytearray()
    send_deadline = time.monotonic() + 85.0
    while True:
        now = time.monotonic()
        rem = send_deadline - now
        if rem <= 0:
            emit("ACK:ERR:send_timeout:Delivery status unknown: timed out waiting for confirmation;")
            sys.exit(0)
        stop = False
        if quiet_limit is not None:
            quiet_rem = heard + quiet_limit - now
            stop = quiet_rem <= 0
            rem = max(0, min(rem, quiet_rem))
        r, _, _ = select.select([send_fd, 0], [], [], rem)
        if send_fd in r:
            chunk = os.read(send_fd, 65536)
            if not chunk:
                emit("ACK:ERR:remote_send_failed:Delivery status unknown: hc connect closed before confirmation;")
                sys.exit(0)
            send_buf.extend(chunk)
            nl = send_buf.find(b"\n")
            if nl != -1:
                answered(bytes(send_buf[:nl]))
        if 0 in r:
            stop = told_to_stop()
        if stop:
            # Hanging up withdraws it, unless the core has answered already.
            send_proc.kill()
            send_proc.wait(timeout=2)
            send_buf.extend(send_proc.stdout.read())
            nl = send_buf.find(b"\n")
            if nl != -1:
                answered(bytes(send_buf[:nl]))
            emit("ACK:ERR:withdrawn:;")
            sys.exit(0)
except Exception as e:
    if not dispatched:
        cleanup_written()
    msg = str(e).replace(";", " ").replace("\n", " ")
    emit(f"ACK:ERR:remote_send_failed:{msg};")
finally:
    if msg_dir_fd is not None:
        try:
            os.close(msg_dir_fd)
        except OSError:
            pass
    if send_proc is not None:
        try:
            send_proc.kill()
            send_proc.wait(timeout=2)
        except Exception:
            pass
"#;

/// Strips ANSI CSI sequences (`\x1b[...<letter>`) from PTY output so the
/// Mac-side handshake reader can reliably extract `READY:...;` / `ACK:...;`
/// markers even across initial screen repaints.
fn strip_ansi_csi(input: &str) -> String {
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

enum HelperEvent {
    /// `version` is that of the core running there; empty if it did not say.
    Ready {
        core_id: String,
        nonce: String,
        version: String,
    },
    Verified,
    AckOk,
    AckErr {
        code: String,
        message: String,
    },
    Closed,
}

struct HelperSink {
    buf: String,
    tx: std::sync::mpsc::Sender<HelperEvent>,
    sent_ready: bool,
    sent_verified: bool,
    sent_ack: bool,
}

impl HelperSink {
    fn new() -> (Self, std::sync::mpsc::Receiver<HelperEvent>) {
        let (tx, rx) = std::sync::mpsc::channel();
        (
            Self {
                buf: String::new(),
                tx,
                sent_ready: false,
                sent_verified: false,
                sent_ack: false,
            },
            rx,
        )
    }

    fn scan(&mut self) {
        let clean = strip_ansi_csi(&self.buf);
        if !self.sent_ready
            && let Some(pos) = clean.find("READY:")
            && let Some(end) = clean[pos..].find(';')
        {
            let body = &clean[pos + 6..pos + end];
            if let Some((core_id, rest)) = body.split_once(':') {
                let (nonce, version) = rest.split_once(':').unwrap_or((rest, ""));
                self.sent_ready = true;
                let _ = self.tx.send(HelperEvent::Ready {
                    core_id: core_id.trim().to_owned(),
                    nonce: nonce.trim().to_owned(),
                    version: version.trim().to_owned(),
                });
            }
        }
        if !self.sent_verified && clean.contains("VERIFIED:;") {
            self.sent_verified = true;
            let _ = self.tx.send(HelperEvent::Verified);
        }
        if !self.sent_ack
            && let Some(pos) = clean.find("ACK:")
            && let Some(end) = clean[pos..].find(';')
        {
            let body = &clean[pos + 4..pos + end];
            self.sent_ack = true;
            if body == "OK" {
                let _ = self.tx.send(HelperEvent::AckOk);
            } else if let Some(rest) = body.strip_prefix("ERR:") {
                let (code, message) = rest.split_once(':').unwrap_or((rest, ""));
                let _ = self.tx.send(HelperEvent::AckErr {
                    code: code.trim().to_owned(),
                    message: message.trim().to_owned(),
                });
            }
        }
    }
}

impl AttachSink for HelperSink {
    fn data(&mut self, bytes: &[u8]) {
        self.buf.push_str(&String::from_utf8_lossy(bytes));
        self.scan();
    }

    fn closed(&mut self, _: Value) {
        self.scan();
        let _ = self.tx.send(HelperEvent::Closed);
    }
}

/// Resolve the live permanent core ID for a remote terminal address (`machine/tN`).
fn machine_id_for_address(hc: &HcClient, address: &str) -> Option<String> {
    let (machine_name, _) = address.split_once('/')?;
    hc.machines()
        .ok()?
        .into_iter()
        .find(|m| m.name == machine_name && !m.id.is_empty())
        .map(|m| m.id)
}

/// `terminal.send` waits out a person's unfinished draft for up to a
/// minute before it gives its answer.
const SEND_TIMEOUT: Duration = Duration::from_secs(90);

/// Takes back a message that [`Control::send`] is having typed on an SSH host
/// (see [`Control::withdrawal`]). Copies are one and the same.
#[derive(Clone, Debug, Default)]
pub struct Withdrawal(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Withdrawal {
    /// The message is not to be typed any more, if it has not been yet. The
    /// `send` under way then ends, with the code `withdrawn` once the host has
    /// said that it will not be.
    pub fn withdraw(&self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }

    fn is_withdrawn(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// How often a send that can be withdrawn looks whether it was.
const WITHDRAWN_POLL: Duration = Duration::from_millis(50);
/// How long the helper on a host has to say what became of a message that was
/// withdrawn.
const WITHDRAWN_WITHIN: Duration = Duration::from_secs(3);
/// How often the helper is told that a message that can be withdrawn is still
/// wanted, and how many seconds it waits for that before it withdraws it.
const KEEP_EVERY: Duration = Duration::from_secs(1);
const QUIET_LIMIT_SECS: u64 = 10;

/// Context present when `tempest` / `tempest mcp` runs inside an SSH host
/// terminal managed by Tempest on another machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostContext {
    /// herdr-core's name for this machine (`TEMPEST_HOST_MACHINE`).
    pub machine: String,
    /// Absolute folder path on this machine (`TEMPEST_HOST_FOLDER`, or `cwd`).
    pub folder: String,
}

/// Who is asking, taken from the environment Tempest gives every terminal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Caller {
    /// `TEMPEST_AGENT_ID`: set in agent tabs.
    pub agent_id: Option<String>,
    /// `TEMPEST_WORKSPACE_PATH`, or failing that `TEMPEST_WORKTREE_PATH`. Every
    /// build sets the old name, but builds from before worktrees were called
    /// that do not set or clear the new one, so in their terminals it can be a
    /// stale value inherited from a Tempest that started them.
    pub worktree_path: Option<String>,
    pub cwd: String,
    /// `HC_TERMINAL_ID`: the caller's own terminal in herdr-core.
    pub hc_terminal: Option<String>,
    /// Set when running on an SSH host managed by Tempest.
    pub host: Option<HostContext>,
}

impl Caller {
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>, cwd: String) -> Caller {
        let var =
            |name: &str| env(name).map(|value| value.trim().to_owned()).filter(|v| !v.is_empty());
        let worktree_path = var("TEMPEST_WORKSPACE_PATH").or_else(|| var("TEMPEST_WORKTREE_PATH"));
        let host = var(HOST_MACHINE_ENV)
            .filter(|machine| hosts::host_path(machine, "/").is_some())
            .map(|machine| {
                let folder = var(HOST_FOLDER_ENV)
                    .filter(|p| p.starts_with('/'))
                    .or_else(|| {
                        worktree_path
                            .as_deref()
                            .and_then(hosts::parse_host_path)
                            .and_then(|(m, path)| (m == machine).then(|| path.to_owned()))
                    })
                    .unwrap_or_else(|| cwd.clone());
                HostContext { machine, folder }
            });
        Caller {
            agent_id: var("TEMPEST_AGENT_ID"),
            worktree_path,
            cwd,
            hc_terminal: var("HC_TERMINAL_ID"),
            host,
        }
    }

    /// Where the caller is, for commands that default to "here".
    fn context_path(&self) -> &str {
        self.worktree_path.as_deref().unwrap_or(&self.cwd)
    }
}

/// One of Tempest's agent terminals, as herdr-core describes it.
#[derive(Clone, Debug)]
struct Agent {
    id: String,
    kind: AgentKind,
    terminal: HcTerminal,
}

impl Agent {
    fn of(terminal: HcTerminal) -> Option<Agent> {
        let id = terminal.labels.get(labels::TERMINAL)?.clone();
        let kind = AgentKind::parse(terminal.labels.get(labels::KIND)?)?;
        Some(Agent { id, kind, terminal })
    }

    fn label(&self, name: &str) -> Option<String> {
        self.terminal.labels.get(name).filter(|value| !value.is_empty()).cloned()
    }

    fn worktree_path(&self) -> String {
        self.label(labels::WORKTREE).unwrap_or_default()
    }

    fn tab_label(&self) -> String {
        self.label(labels::LABEL).unwrap_or_else(|| self.kind.default_label().to_owned())
    }

    fn capabilities(&self) -> ActivityCapabilities {
        // A terminal the app opened carries no word either way; once its
        // agent has reported a status, its hooks are evidently working.
        let hooks = match self.label(labels::HOOKS).as_deref() {
            Some("0") => Some(false),
            Some(_) => Some(true),
            None => None,
        };
        ActivityCapabilities::of(self.kind, hooks, self.label(labels::HOOKS_REASON).as_deref())
    }

    fn activity(&self) -> ActivityLabel {
        if !self.terminal.is_live() {
            return ActivityLabel::Unknown;
        }
        match self.terminal.reported_state() {
            Some("working") => ActivityLabel::Working,
            Some("blocked") => ActivityLabel::NeedsInput,
            Some(_) => ActivityLabel::Idle,
            None => ActivityLabel::Unknown,
        }
    }
}

/// What ending a terminal would interrupt, if anything: an agent that is
/// working, waiting for an answer, or cannot be told to be idle, or a
/// program running in a shell.
pub fn busy_doing(terminal: &HcTerminal) -> Option<String> {
    if !terminal.is_live() {
        return None;
    }
    if let Some(agent) = Agent::of(terminal.clone()) {
        return match agent.activity() {
            ActivityLabel::Working => Some("working".to_owned()),
            ActivityLabel::NeedsInput => Some("waiting for the user's answer".to_owned()),
            ActivityLabel::Unknown => {
                Some("running, without saying whether it is working".to_owned())
            }
            ActivityLabel::Idle => None,
        };
    }
    let program = terminal.foreground.as_ref()?;
    (!program.is_shell_at_prompt()).then(|| format!("running {}", program.name))
}

/// Why a repository that cannot have worktrees on hosts gets none on `machine`.
fn not_on_host(repo: &SourceRepo, machine: &str) -> ControlError {
    ControlError::bad_request(format!(
        "No worktree of {} can be made on {machine}: a Jujutsu repository needs a .git folder beside .jj for that.",
        one_line(&repo.name)
    ))
}

fn safe_hc_error_code<'a>(kind: &'a str, raw_message: &str, cleaned_message: &str) -> &'a str {
    let valid_shape = !kind.is_empty()
        && kind.len() <= 64
        && kind.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    if !valid_shape || tempest_core::redact::without_secrets_in_output(kind) != kind {
        return "herdr_core_error";
    }
    // Also reject tokens embedded after an underscore (for example
    // `failed_ptk_example12345`), where the leading `_` would otherwise mask
    // the provider-token word boundary.
    for (idx, _) in kind.match_indices('_') {
        let suffix = &kind[idx + 1..];
        if !suffix.is_empty() && tempest_core::redact::without_secrets_in_output(suffix) != suffix {
            return "herdr_core_error";
        }
    }
    // Reject a refusal code whose value was redacted out of its own message
    // (for example `kind = "orchid-417"` alongside `PASSWORD=orchid-417` or a
    // credential-bearing URL).
    if raw_message.contains(kind) && !cleaned_message.contains(kind) {
        return "herdr_core_error";
    }
    // Use a non-base64 separator line so an unterminated PEM block in
    // `raw_message` cannot swallow an unrelated error code on the final line.
    let paired = format!("{raw_message}\n-- code --\n{kind}");
    if tempest_core::redact::without_secrets_in_output(&paired).rsplit('\n').next() != Some(kind) {
        return "herdr_core_error";
    }
    kind
}

fn hc_error(error: HcError) -> ControlError {
    match error {
        HcError::Refused { kind, message } => {
            let (cleaned, secrets) = clean_message_with_secrets_collecting(&message, &[]);
            let code = safe_hc_error_code(&kind, &message, &cleaned);
            ControlError::new(500, code, cleaned).with_collected_secrets(secrets)
        }
        other => {
            let (cleaned, secrets) = clean_message_with_secrets_collecting(&other.to_string(), &[]);
            ControlError::new(503, "herdr_core_unavailable", cleaned)
                .with_collected_secrets(secrets)
        }
    }
}

/// Why the terminal of the agent `id` was not started, on `machine` if it was
/// to be on another. Where it may be running all the same, this says so.
fn run_error(
    error: HcError,
    id: &str,
    machine: Option<&str>,
    known_secrets: &[String],
) -> ControlError {
    let failed = |message, secrets| {
        ControlError::new(500, "pty_create_failed", message).with_collected_secrets(secrets)
    };
    // Hide secrets (including configured Keychain values forwarded to this
    // launch) and strip escape sequences/control characters for both refused
    // launches and launches that may have gone through.
    let raw_reason = error.to_string();
    let (mut reason, mut secrets) =
        clean_message_with_secrets_collecting(&raw_reason, known_secrets);
    if !error.may_be_done() {
        return failed(reason, secrets);
    }
    let unlisted = match (error.kind(), machine) {
        (Some("unreadable"), _) => {
            " It can be missing there, as the list leaves out what this version cannot read."
                .to_owned()
        }
        (_, Some(machine)) => {
            let (_, machine_secrets) =
                clean_message_with_secrets_collecting(machine, known_secrets);
            let machine_had_secrets = !machine_secrets.is_empty();
            secrets.merge_from(machine_secrets);
            let shown = tempest_core::redact::without_secrets_in_plain_output_with_known_and_extra(
                machine,
                known_secrets,
                &secrets,
            );
            if machine_had_secrets {
                reason = tempest_core::redact::without_secrets_in_plain_output_with_known_and_extra(
                    &raw_reason,
                    known_secrets,
                    &secrets,
                );
            }
            format!(" It is listed only while {shown} is connected.")
        }
        _ => String::new(),
    };
    let sep = if reason.ends_with('.') { "" } else { "." };
    let message = format!(
        "{reason}{sep} The agent may be running all the same: before starting another, look for {id} in the list of all agents.{unlisted}"
    );
    ControlError { agent_may_be_running: true, ..failed(message, secrets) }
}

/// `refuse_bypass` on an SSH host.
fn cannot_check_on_host() -> ControlError {
    ControlError::new(
        409,
        "unsupported_on_host",
        "Whether an agent on an SSH host would keep its permission checks cannot be told from here",
    )
}

/// Clean a message for display or agent delivery: hide secrets before
/// stripping escape sequences and control characters, and hide secrets again
/// before converting bare `\r` into `\n` so neither escape sequences inside a
/// scheme nor a carriage return inside a sign-in can bypass redaction.
fn clean_message(text: &str) -> String {
    clean_message_with_secrets(text, &[])
}

/// Like [`clean_message`], also hiding known secret values (such as Keychain
/// variables forwarded to an agent launch) even if a diagnostic quotes them
/// without a header, assignment, or token prefix, and catching bare carriage
/// returns splitting URL schemes or credentials.
fn clean_message_with_secrets(text: &str, known_secrets: &[String]) -> String {
    tempest_core::redact::without_secrets_in_plain_output_with_known(text, known_secrets)
}

/// Like [`clean_message_with_secrets`], also returning any secret values
/// extracted from `text` (including its escape-stripped and `\r`-collapsed
/// views) so sibling errors in the same fan-out run can mask bare copies too.
fn clean_message_with_secrets_collecting(
    text: &str,
    known_secrets: &[String],
) -> (String, tempest_core::redact::CollectedSecrets) {
    let clean = clean_message_with_secrets(text, known_secrets);
    let (_, mut secrets) = tempest_core::redact::without_secrets_in_output_collecting(text);
    let stripped = tempest_core::browser::snapshot::strip_terminal_escapes(text);
    if stripped != text {
        let (_, stripped_secrets) =
            tempest_core::redact::without_secrets_in_output_collecting(&stripped);
        secrets.merge_from(stripped_secrets);
    }
    if stripped.contains('\r') {
        let collapsed = stripped.replace('\r', "");
        let (_, collapsed_secrets) =
            tempest_core::redact::without_secrets_in_output_collecting(&collapsed);
        secrets.merge_from(collapsed_secrets);
    }
    (clean, secrets)
}

/// Secret values injected from the Keychain into a launch environment, named
/// by [`tempest_core::agents::GIVEN_ENV_NAMES`].
fn env_secret_values(env: &BTreeMap<String, String>) -> Vec<String> {
    let Some(names) = env.get(tempest_core::agents::GIVEN_ENV_NAMES) else {
        return Vec::new();
    };
    let mut values = Vec::new();
    for name in names.split(',').map(str::trim).filter(|name| !name.is_empty()) {
        if let Some(value) = env.get(name)
            && !value.is_empty()
            && !values.iter().any(|existing| existing == value)
        {
            values.push(value.clone());
        }
    }
    values
}

/// Secret values configured for `agent` in `secrets` (used so host launch
/// setup failures redact them even before `command.env` is constructed).
fn configured_agent_secrets(
    config: &AppConfig,
    agent: AgentKind,
    secrets: Option<&dyn tempest_core::secrets::SecretStore>,
) -> Vec<String> {
    let Some(store) = secrets else {
        return Vec::new();
    };
    let names = match agent {
        AgentKind::Claude => config.claude_env_var_names.as_deref(),
        AgentKind::Codex => config.codex_env_var_names.as_deref(),
        AgentKind::Pi => config.pi_env_var_names.as_deref(),
        AgentKind::Antigravity => config.antigravity_env_var_names.as_deref(),
        AgentKind::Vibe => config.vibe_env_var_names.as_deref(),
    };
    let mut values = Vec::new();
    for name in names.unwrap_or(&[]) {
        if let Ok(Some(value)) = store.get(name)
            && !value.is_empty()
            && !values.iter().any(|existing| existing == &value)
        {
            values.push(value);
        }
    }
    values
}

/// Why a fan-out run ended early (`message`), and of which contestants `unsure`
/// told that they may be running: whoever asked is not shown the run. Each is
/// cleaned by itself: an escape sequence one does not end would take the rest
/// with it where the whole is cleaned.
pub fn cut_short_message(message: String, unsure: &[String]) -> String {
    let parts = std::iter::once(&message).chain(unsure);
    parts.map(|part| clean_message(part)).collect::<Vec<_>>().join("\n")
}

/// [`cut_short_message`] as an error.
fn cut_short(status: u16, code: &str, message: String, unsure: &[String]) -> ControlError {
    let agent_may_be_running = !unsure.is_empty();
    let message = cut_short_message(message, unsure);
    ControlError { agent_may_be_running, ..ControlError::new(status, code, message) }
}

fn worktree_name_from_path(path: &str) -> Option<String> {
    path.rsplit('/').find(|part| !part.is_empty()).map(str::to_owned)
}

/// Input typed straight into a terminal needs its stream open; nothing
/// that comes back is of interest.
/// Hears a terminal's stream for whether the program has bracketed paste
/// on: each piece says what it last set, if anything.
struct ModeSniffer {
    verdicts: std::sync::mpsc::Sender<Option<bool>>,
    /// The end of the last piece, in case a sequence is split across two.
    tail: Vec<u8>,
}

impl ModeSniffer {
    fn new() -> (ModeSniffer, std::sync::mpsc::Receiver<Option<bool>>) {
        let (verdicts, heard) = std::sync::mpsc::channel();
        (ModeSniffer { verdicts, tail: Vec::new() }, heard)
    }
}

impl AttachSink for ModeSniffer {
    fn data(&mut self, bytes: &[u8]) {
        let mut seen = std::mem::take(&mut self.tail);
        seen.extend_from_slice(bytes);
        let verdict = bracketed_paste_setting(&seen);
        self.tail = seen[seen.len().saturating_sub(32)..].to_vec();
        let _ = self.verdicts.send(verdict);
    }
    fn closed(&mut self, _reason: Value) {}
}

/// Whether the last mode change in `bytes` that names bracketed paste
/// (DEC private mode 2004, alone or among others) turns it on or off.
fn bracketed_paste_setting(bytes: &[u8]) -> Option<bool> {
    let mut setting = None;
    let mut at = 0;
    while at + 2 < bytes.len() {
        if bytes[at] != 0x1b || bytes[at + 1] != b'[' || bytes[at + 2] != b'?' {
            at += 1;
            continue;
        }
        let start = at + 3;
        let mut end = start;
        while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b';') {
            end += 1;
        }
        if end < bytes.len() && matches!(bytes[end], b'h' | b'l') {
            let names = std::str::from_utf8(&bytes[start..end]).unwrap_or_default();
            if names.split(';').any(|mode| mode == "2004") {
                setting = Some(bytes[end] == b'h');
            }
        }
        at = end.max(at + 1);
    }
    setting
}

/// Hands a watched stream to `read_raw`, and lets it know when the stream
/// ends by letting go of the sender.
struct RawSink(Option<mpsc::Sender<Vec<u8>>>);

impl AttachSink for RawSink {
    fn data(&mut self, bytes: &[u8]) {
        if let Some(sender) = &self.0 {
            let _ = sender.send(bytes.to_vec());
        }
    }
    fn closed(&mut self, _reason: Value) {
        self.0 = None;
    }
}

/// How long `agent read --raw` waits for the first piece of a terminal's
/// paint, how long a pause after one means the paint is over, and how long
/// after the first piece it listens at most.
const RAW_READ_FIRST: Duration = Duration::from_secs(5);
const RAW_READ_QUIET: Duration = Duration::from_millis(150);
const RAW_READ_LIMIT: Duration = Duration::from_secs(2);

struct Discard;

impl AttachSink for Discard {
    fn data(&mut self, _bytes: &[u8]) {}
    fn closed(&mut self, _reason: Value) {}
}

type HelperAttachHook = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

pub struct Control {
    hc: HcClient,
    paths: Paths,
    caller: Caller,
    /// `tempest-hook`, if it is installed beside this program.
    pub hook_binary: Option<PathBuf>,
    /// The `tempest` binary, which agents run as their MCP server.
    pub mcp_binary: Option<PathBuf>,
    /// The herdr-core session agents are told they run in, when that is not
    /// the one this process would use by itself.
    pub hc_session: Option<String>,
    /// Whether agents have Tempest's MCP tools, which changes how a
    /// message tells them to reply.
    pub mcp_hint: bool,
    /// Serving `tempest mcp`, whose caller is always an agent, even one
    /// (like Codex) that starts it without `TEMPEST_AGENT_ID`.
    pub serving_agent: bool,
    /// How long one `terminal.wait` call may last.
    pub wait_slice: Duration,
    /// How often to look again when herdr-core has nothing to wait on.
    pub poll: Duration,
    /// How long the app is given to answer a request to archive a worktree.
    pub app_wait: Duration,
    /// MCP tool toggles propagated from the Mac when running on an SSH host.
    pub mcp_tools_override: Option<McpToolConfig>,
    /// Configured extra agent arguments propagated from the Mac when running on an SSH host.
    pub host_agent_args: Option<HostAgentArgs>,
    /// The Mac's Change Review setting when running on an SSH host, for the
    /// agents launched from there.
    pub host_change_review: ChangeReviewMode,
    /// Variables for the agents started on SSH hosts from this Mac, such as
    /// where they reach this Mac's ssh-agent when it is forwarded there.
    pub host_env: BTreeMap<String, String>,
    /// Optional binary resolver override for host launches (used in tests so
    /// host launches never invoke the real system agent CLIs).
    pub host_path_resolver: Option<PathResolver>,
    /// Set for a message to an agent on an SSH host that must not be typed
    /// once it is withdrawn, or once that host cannot hear from here. It is
    /// refused with `herdr_core_too_old`, before it is sent there, if the core
    /// running there would type it all the same. (On this machine,
    /// [`HcClient::hang_up`] withdraws one.)
    pub withdrawal: Option<Withdrawal>,
    manager: Option<WorktreeManager>,
    /// Optional test hook invoked immediately before launching the remote
    /// handshake helper, allowing integration tests to deterministically
    /// rebind an SSH alias right before dispatch.
    before_remote_send_hook: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    /// Optional test hook invoked between resolving the target agent by ID and
    /// resolving its owning machine core ID from the alias.
    before_machine_id_lookup_hook: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    /// Optional test hook invoked right after remote `ACK:OK;` and before
    /// post-send bookkeeping (inbox persistence).
    after_remote_ack_hook: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    /// Optional test hook invoked right after `run_ephemeral` returns the
    /// helper address and immediately before `attach_checked`, allowing tests
    /// to rebind an SSH alias between helper creation and attach.
    before_helper_attach_hook: Option<HelperAttachHook>,
    /// Ask Linear and ptrack about issues for `from_issue`; tests give
    /// stand-ins.
    trackers: tempest_linear::Providers,
}

impl Control {
    pub fn new(hc: HcClient, paths: Paths, caller: Caller) -> Control {
        let trackers = tempest_linear::provider::from_paths(&paths);
        let app_wait = match caller.host {
            Some(_) => archive_request::HOST_ANSWER_WAIT,
            None => archive_request::ANSWER_WAIT,
        };
        Control {
            hc,
            paths,
            caller,
            hook_binary: None,
            mcp_binary: None,
            hc_session: None,
            mcp_hint: false,
            serving_agent: false,
            wait_slice: Duration::from_secs(8),
            poll: Duration::from_millis(500),
            app_wait,
            mcp_tools_override: None,
            host_agent_args: None,
            host_change_review: ChangeReviewMode::Off,
            host_env: BTreeMap::new(),
            host_path_resolver: None,
            withdrawal: None,
            manager: None,
            before_remote_send_hook: None,
            before_machine_id_lookup_hook: None,
            after_remote_ack_hook: None,
            before_helper_attach_hook: None,
            trackers,
        }
    }

    #[doc(hidden)]
    pub fn set_before_remote_send_hook(
        &mut self,
        hook: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    ) {
        self.before_remote_send_hook = hook;
    }

    #[doc(hidden)]
    pub fn set_before_machine_id_lookup_hook(
        &mut self,
        hook: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    ) {
        self.before_machine_id_lookup_hook = hook;
    }

    #[doc(hidden)]
    pub fn set_after_remote_ack_hook(
        &mut self,
        hook: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    ) {
        self.after_remote_ack_hook = hook;
    }

    #[doc(hidden)]
    /// Use `provider` for its tracker's issues.
    pub fn set_issue_provider(&mut self, provider: tempest_linear::LinearIssueProvider) {
        let tracker = provider.client().tracker();
        self.trackers[tracker] = provider;
    }

    pub fn set_before_helper_attach_hook(&mut self, hook: Option<HelperAttachHook>) {
        self.before_helper_attach_hook = hook;
    }

    /// True when this control instance is running inside an SSH host terminal.
    pub fn is_on_host(&self) -> bool {
        self.caller.host.is_some()
    }

    /// Name of the SSH host machine when running in host mode.
    pub fn host_machine(&self) -> Option<&str> {
        self.caller.host.as_ref().map(|host| host.machine.as_str())
    }

    /// The repositories and worktrees, loaded on first use: finding them
    /// asks the version control tools, which takes a moment.
    pub fn manager(&mut self) -> &mut WorktreeManager {
        let paths = &self.paths;
        self.manager.get_or_insert_with(|| {
            WorktreeManager::load(paths.clone(), PathResolver::default(), &|_| false)
        })
    }

    fn repos_and_worktrees(&mut self) -> (Vec<SourceRepo>, Vec<Worktree>) {
        let manager = self.manager();
        (manager.repos(), manager.all_worktrees())
    }

    // --- Agents in herdr-core ---

    /// In host mode, ignore terminals federated from other machines attached
    /// to this host's herdr-core (their addresses contain `machine/id`).
    fn visible_in_this_core(&self, terminal: &HcTerminal) -> bool {
        !self.is_on_host() || !terminal.address.contains('/')
    }

    fn ensure_host_agent_control_enabled(&self) -> Result<(), ControlError> {
        if self.is_on_host()
            && self
                .mcp_tools_override
                .as_ref()
                .is_some_and(|tools| tools.agent_control == Some(false))
        {
            return Err(ControlError::new(
                403,
                "tool_disabled",
                "Agent control is disabled in Tempest settings.",
            ));
        }
        Ok(())
    }

    /// Canonical preference ordering shared by listing and ID lookup: live
    /// terminals beat finished ones, local terminals (`!address.contains('/')`)
    /// always beat remote duplicates so a federated host can never shadow a
    /// local agent, and oldest wins ties consistently.
    fn agent_priority(terminal: &HcTerminal) -> (bool, bool, u64) {
        (!terminal.is_live(), terminal.address.contains('/'), terminal.created_ms)
    }

    /// Number of live coding agents across this core that count toward the
    /// global concurrent-agent cap: idle and finished agents are left out
    /// (see [`tempest_core::fan_out::counts_toward_agent_cap`]).
    pub fn active_agent_count(&self) -> Result<usize, ControlError> {
        Ok(self
            .all_agents()?
            .iter()
            .filter(|agent| {
                agent.terminal.is_live()
                    && tempest_core::fan_out::counts_toward_agent_cap(
                        agent.terminal.reported_state(),
                    )
            })
            .count())
    }

    /// True if any live **local** coding-agent terminal in `worktree_path` is
    /// still running (working, needs_input, unknown, or idle). Queries
    /// `hc.list_all` directly BEFORE agent-ID deduplication and ignores
    /// federated remote terminals (`address.contains('/')`) so a remote machine
    /// sharing the same filesystem path can never interfere with local cleanup
    /// or shadow a local agent.
    pub fn has_live_local_agent_in_worktree(
        &self,
        worktree_path: &str,
    ) -> Result<bool, ControlError> {
        let ours = BTreeMap::from([(labels::OWNER.to_owned(), "1".to_owned())]);
        let target_canonical = std::fs::canonicalize(worktree_path).ok();
        Ok(self
            .hc
            .list_all(&ours)
            .map_err(hc_error)?
            .into_iter()
            .filter(|terminal| !terminal.address.contains('/') && terminal.is_live())
            .filter_map(Agent::of)
            .any(|agent| {
                agent.label(labels::WORKTREE).as_deref().is_some_and(|label_wt| {
                    label_wt == worktree_path
                        || target_canonical.as_ref().is_some_and(|canon| {
                            std::fs::canonicalize(label_wt)
                                .ok()
                                .as_ref()
                                .is_some_and(|l| l == canon)
                        })
                })
            }))
    }

    /// Whether an agent still runs in a worktree on an SSH host, given as
    /// its `ssh://` path. The host must be connected for this to say so.
    pub fn has_live_agent_in_host_worktree(
        &self,
        worktree_path: &str,
    ) -> Result<bool, ControlError> {
        let there = BTreeMap::from([
            (labels::OWNER.to_owned(), "1".to_owned()),
            (labels::WORKTREE.to_owned(), worktree_path.to_owned()),
        ]);
        let terminals = self.hc.list_all(&there).map_err(hc_error)?;
        Ok(terminals.into_iter().filter(HcTerminal::is_live).any(|t| Agent::of(t).is_some()))
    }

    /// Every agent terminal, live local ones first where an id appears twice.
    fn all_agents(&self) -> Result<Vec<Agent>, ControlError> {
        let ours = BTreeMap::from([(labels::OWNER.to_owned(), "1".to_owned())]);
        let mut agents: Vec<Agent> = self
            .hc
            .list_all(&ours)
            .map_err(hc_error)?
            .into_iter()
            .filter(|terminal| self.visible_in_this_core(terminal))
            .filter_map(Agent::of)
            .collect();
        agents.sort_by_key(|agent| Self::agent_priority(&agent.terminal));
        let mut seen = std::collections::HashSet::new();
        agents.retain(|agent| seen.insert(agent.id.clone()));
        agents.sort_by_key(|agent| agent.terminal.created_ms);
        Ok(agents)
    }

    fn find_agent(&self, id: &str) -> Result<Option<Agent>, ControlError> {
        let wanted = BTreeMap::from([
            (labels::OWNER.to_owned(), "1".to_owned()),
            (labels::TERMINAL.to_owned(), id.to_owned()),
        ]);
        let mut found: Vec<HcTerminal> = self
            .hc
            .list_all(&wanted)
            .map_err(hc_error)?
            .into_iter()
            .filter(|terminal| self.visible_in_this_core(terminal))
            .collect();
        found.sort_by_key(Self::agent_priority);
        // If no live local terminal holds `id`, refuse if multiple live remote
        // terminals on different machines share the same `id` so we never
        // route a command to the wrong host.
        let has_live_local = found.iter().any(|t| t.is_live() && !t.address.contains('/'));
        if !has_live_local {
            let live_machines: std::collections::HashSet<&str> = found
                .iter()
                .filter(|t| t.is_live())
                .filter_map(|t| t.address.split_once('/').map(|(m, _)| m))
                .collect();
            if live_machines.len() > 1 {
                return Err(ControlError::new(
                    409,
                    "ambiguous_agent_id",
                    format!(
                        "Agent id '{id}' is live on multiple remote hosts; cannot route safely without ambiguity."
                    ),
                ));
            }
        }
        let Some(terminal) = found.into_iter().next() else {
            return Ok(None);
        };
        match Agent::of(terminal) {
            Some(agent) => Ok(Some(agent)),
            None => Err(ControlError::new(
                403,
                "not_an_agent",
                format!(
                    "Terminal {id} is not a coding-agent tab (only claude, codex, pi, antigravity and vibe tabs can be controlled)"
                ),
            )),
        }
    }

    /// Resolve an agent requiring exact match on supplied concrete identity
    /// (`address`, `worktree`, `kind`, and for remote targets `machine_target` /
    /// `machine_id` + `instance` / `created_ms`). Unlike [`find_agent`], this
    /// never falls back to a colliding local/other-host terminal when the
    /// expected live instance has disappeared or been replaced.
    fn find_agent_exact(&self, params: &SendMessageParams) -> Result<Agent, ControlError> {
        let id = params.target_id.trim();
        if id.is_empty() {
            return Err(ControlError::bad_request("Agent id is required"));
        }
        let wanted = BTreeMap::from([
            (labels::OWNER.to_owned(), "1".to_owned()),
            (labels::TERMINAL.to_owned(), id.to_owned()),
        ]);
        let (found, machines) = self.hc.list_with_machines(&wanted).map_err(hc_error)?;

        // For remote targets, verify the pinned SSH host identity up front so
        // a host replacement reusing the same short address and labels fails
        // closed with `target_changed`.
        let remote_machine = params
            .expected_address
            .as_deref()
            .and_then(|addr| addr.split_once('/').map(|(m, _)| m));
        if let Some(machine_name) = remote_machine {
            if params.expected_machine_id.as_deref().is_none_or(str::is_empty) {
                return Err(ControlError::new(
                    409,
                    "target_changed",
                    format!(
                        "Refusing remote send to {machine_name}: missing pinned remote core id."
                    ),
                ));
            }
            if params.expected_instance.is_none() && params.expected_created_ms.is_none() {
                return Err(ControlError::new(
                    409,
                    "target_changed",
                    format!(
                        "Refusing remote send to {machine_name}: missing pinned terminal instance identity."
                    ),
                ));
            }
            let Some(machine) =
                machines.iter().find(|m| m.name == machine_name && m.is_connected())
            else {
                return Err(ControlError::new(
                    409,
                    "agent_not_running",
                    format!("SSH host {machine_name} is not connected"),
                ));
            };
            if params.expected_machine_target.as_deref().is_some_and(|want| machine.target != want)
                || params
                    .expected_machine_id
                    .as_deref()
                    .is_some_and(|want| machine.id.is_empty() || machine.id != want)
            {
                return Err(ControlError::new(
                    409,
                    "target_changed",
                    format!("SSH target for {machine_name} changed; send refused."),
                ));
            }
        }

        let mut live: Vec<HcTerminal> = found
            .into_iter()
            .filter(|terminal| self.visible_in_this_core(terminal) && terminal.is_live())
            .filter(|terminal| {
                params.expected_address.as_deref().is_none_or(|addr| terminal.address == addr)
                    && params.expected_worktree.as_deref().is_none_or(|wt| {
                        terminal.labels.get(labels::WORKTREE).map(String::as_str) == Some(wt)
                    })
                    && params.expected_kind.as_deref().is_none_or(|kind| {
                        terminal.labels.get(labels::KIND).map(String::as_str) == Some(kind)
                    })
                    && params.expected_instance.as_deref().is_none_or(|inst| {
                        terminal.labels.get(labels::INSTANCE).map(String::as_str) == Some(inst)
                    })
                    && params.expected_created_ms.is_none_or(|ts| terminal.created_ms == ts)
            })
            .collect();
        if live.len() > 1 {
            return Err(ControlError::new(
                409,
                "ambiguous_agent_id",
                format!(
                    "Agent id '{id}' matches multiple live terminals; cannot route safely without ambiguity."
                ),
            ));
        }
        let Some(terminal) = live.pop() else {
            return Err(ControlError::new(
                409,
                "agent_not_running",
                format!("Agent {id} is not running"),
            ));
        };
        // If `expected_address` wasn't explicitly set but the matched live
        // terminal is remote, still verify any pinned remote host constraints.
        if remote_machine.is_none()
            && let Some((machine_name, _)) = terminal.address.split_once('/')
        {
            if params.expected_machine_id.as_deref().is_none_or(str::is_empty) {
                return Err(ControlError::new(
                    409,
                    "target_changed",
                    format!(
                        "Refusing remote send to {machine_name}: missing pinned remote core id."
                    ),
                ));
            }
            if params.expected_instance.is_none() && params.expected_created_ms.is_none() {
                return Err(ControlError::new(
                    409,
                    "target_changed",
                    format!(
                        "Refusing remote send to {machine_name}: missing pinned terminal instance identity."
                    ),
                ));
            }
            let Some(machine) =
                machines.iter().find(|m| m.name == machine_name && m.is_connected())
            else {
                return Err(ControlError::new(
                    409,
                    "agent_not_running",
                    format!("SSH host {machine_name} is not connected"),
                ));
            };
            if params.expected_machine_target.as_deref().is_some_and(|want| machine.target != want)
                || params
                    .expected_machine_id
                    .as_deref()
                    .is_some_and(|want| machine.id.is_empty() || machine.id != want)
            {
                return Err(ControlError::new(
                    409,
                    "target_changed",
                    format!("SSH target for {machine_name} changed; send refused."),
                ));
            }
        }
        Agent::of(terminal).ok_or_else(|| {
            ControlError::new(
                403,
                "not_an_agent",
                format!(
                    "Terminal {id} is not a coding-agent tab (only claude, codex, pi, antigravity and vibe tabs can be controlled)"
                ),
            )
        })
    }

    /// The agent a command targets, or why it cannot be one.
    fn agent(&self, id: &str) -> Result<Agent, ControlError> {
        let id = id.trim();
        if id.is_empty() {
            return Err(ControlError::bad_request("Agent id is required"));
        }
        self.find_agent(id)?.ok_or_else(|| {
            ControlError::not_found("agent_not_found", format!("Agent not found: {id}"))
        })
    }

    fn info(&self, agent: &Agent, worktrees: &[Worktree]) -> AgentInfo {
        let worktree_path = agent.worktree_path();
        let worktree = worktrees.iter().find(|worktree| worktree.path == worktree_path);
        AgentInfo {
            id: agent.id.clone(),
            kind: agent.kind,
            label: agent.tab_label(),
            worktree_id: worktree.map(|worktree| worktree.id.clone()),
            worktree_name: worktree
                .map(|worktree| worktree.name.clone())
                .or_else(|| worktree_name_from_path(&worktree_path)),
            worktree_path,
            running: agent.terminal.is_live(),
            pid: agent.terminal.pid,
            session_id: agent.label(labels::SESSION),
            activity_state: agent.activity(),
            activity_capabilities: agent.capabilities(),
            parent_agent_id: agent.label(labels::PARENT),
            last_sender_agent_id: agent.label(labels::SENDER),
            queued_message_count: 0,
            user_typing: None,
            created_at: Some(iso8601(agent.terminal.created_ms)),
            notify_on_complete: agent.label(labels::NOTIFY_ON_COMPLETE).as_deref() != Some("0"),
            omlx: agent.label(labels::OMLX).as_deref() == Some("1"),
        }
    }

    /// Who a message is from, if the sender is an agent Tempest knows.
    fn sender(&self, from: Option<&str>) -> Result<Option<Sender>, ControlError> {
        let Some(id) =
            from.map(str::trim).filter(|id| !id.is_empty()).or(self.caller.agent_id.as_deref())
        else {
            return Ok(None);
        };
        // A sender that is not an agent tab simply sends without a header.
        let agent = match self.find_agent(id) {
            Ok(agent) => agent,
            Err(error) if error.code == "not_an_agent" => None,
            Err(error) => return Err(error),
        };
        Ok(agent.map(|agent| {
            let worktree = worktree_name_from_path(&agent.worktree_path());
            Sender::new(agent.id.clone(), agent.kind, worktree.as_deref())
        }))
    }

    // --- Repositories and worktrees ---

    pub fn repos(&mut self) -> Vec<RepoInfo> {
        self.manager()
            .repos()
            .into_iter()
            .map(|repo| RepoInfo {
                id: repo.id,
                name: repo.name,
                path: repo.path,
                vcs_type: serde_json::to_value(repo.vcs_type)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_default(),
            })
            .collect()
    }

    /// Like [`Control::repos`], refusing with a clear error when called on an
    /// SSH host where Tempest repositories are not managed.
    pub fn repos_checked(&mut self) -> Result<Vec<RepoInfo>, ControlError> {
        if let Some(host) = &self.caller.host {
            return Err(ControlError::new(
                400,
                "unsupported_on_host",
                format!(
                    "list_repos is not supported on SSH host '{}': Tempest repositories are configured on the local Mac, not on this host.",
                    host.machine
                ),
            ));
        }
        Ok(self.repos())
    }

    fn worktree_info(repo: &SourceRepo, worktree: &Worktree, agents: &[Agent]) -> WorktreeInfo {
        let activity = agents
            .iter()
            .filter(|agent| agent.terminal.is_live() && agent.worktree_path() == worktree.path)
            .map(Agent::activity)
            .min_by_key(|activity| match activity {
                ActivityLabel::NeedsInput => 0,
                ActivityLabel::Working => 1,
                ActivityLabel::Idle => 2,
                ActivityLabel::Unknown => 3,
            });
        WorktreeInfo {
            id: worktree.id.clone(),
            name: worktree.name.clone(),
            path: worktree.path.clone(),
            repo_id: repo.id.clone(),
            repo_name: repo.name.clone(),
            repo_path: repo.path.clone(),
            title: worktree.title.clone(),
            // tempest2's older field, which its callers may still read.
            status: match activity {
                Some(ActivityLabel::NeedsInput) => "needsInput",
                Some(ActivityLabel::Working) => "working",
                _ => "idle",
            }
            .to_owned(),
            activity_state: match activity {
                Some(ActivityLabel::NeedsInput) => "needs_input",
                Some(ActivityLabel::Working) => "working",
                Some(ActivityLabel::Idle) => "idle",
                Some(ActivityLabel::Unknown) => "unknown",
                None => "none",
            }
            .to_owned(),
        }
    }

    pub fn worktrees(&mut self, repo: Option<&str>) -> Result<Vec<WorktreeInfo>, ControlError> {
        if let Some(host) = &self.caller.host {
            return Err(ControlError::new(
                400,
                "unsupported_on_host",
                format!(
                    "list_worktrees is not supported on SSH host '{}': folders on this host are opened individually rather than as managed Tempest worktrees. Use launch_agent with your current folder or an absolute path on this host.",
                    host.machine
                ),
            ));
        }
        let (repos, all) = self.repos_and_worktrees();
        let only = match repo.map(str::trim).filter(|repo| !repo.is_empty()) {
            Some(spec) => Some(resolve::repo(&repos, &all, Some(spec), None)?.id.clone()),
            None => None,
        };
        let agents = self.all_agents()?;
        Ok(repos
            .iter()
            .filter(|repo| only.as_ref().is_none_or(|id| *id == repo.id))
            .flat_map(|repo| {
                all.iter()
                    .filter(|worktree| worktree.repo_path == repo.path)
                    .map(|worktree| Self::worktree_info(repo, worktree, &agents))
                    .collect::<Vec<_>>()
            })
            .collect())
    }

    pub fn create_worktree(
        &mut self,
        params: CreateWorktreeParams,
    ) -> Result<CreateWorktreeResult, ControlError> {
        if let Some(host) = &self.caller.host {
            return Err(ControlError::new(
                400,
                "unsupported_on_host",
                format!(
                    "create_worktree is not supported on SSH host '{}': managed worktrees are not available on remote hosts yet. Create a directory or git worktree directly on this host and pass its path to launch_agent.",
                    host.machine
                ),
            ));
        }
        let name = params.name.trim().to_owned();
        let from_pr =
            params.from_pr.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let from_issue = params
            .from_issue
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if from_pr.is_some() && from_issue.is_some() {
            return Err(ControlError::bad_request("Pass either from_pr or from_issue, not both"));
        }
        if name.is_empty() && from_pr.is_none() && from_issue.is_none() {
            return Err(ControlError::bad_request("Worktree name is required"));
        }
        if from_pr.is_some() && (params.branch.is_some() || params.use_existing_branch) {
            return Err(ControlError::bad_request(
                "from_pr cannot be combined with branch or use_existing_branch",
            ));
        }
        if from_issue.is_some() && params.use_existing_branch {
            return Err(ControlError::bad_request(
                "from_issue creates a new branch and cannot be combined with use_existing_branch",
            ));
        }
        if params.plan_mode && params.agent.is_some_and(|agent| agent != AgentKind::Claude) {
            return Err(ControlError::new(
                400,
                "unsupported_option",
                "--plan-mode is only supported for claude",
            ));
        }
        if params.omlx && params.agent.is_none() {
            return Err(ControlError::bad_request("omlx requires agent"));
        }
        if params.omlx && params.agent.is_some_and(|agent| !agent.supports_omlx()) {
            return Err(ControlError::new(
                400,
                "unsupported_option",
                "--omlx is only supported for claude, codex, pi, and vibe",
            ));
        }
        let want = crate::placement::parse_want(params.place.as_deref());
        if params.omlx && matches!(want, Want::Host(_)) {
            return Err(ControlError::new(
                400,
                "unsupported_option",
                "oMLX local models are only available on this Mac, not on SSH hosts",
            ));
        }
        if params.omlx
            && let Some(agent) = params.agent
        {
            if let Some(model) = params.model.as_deref().map(str::trim).filter(|m| !m.is_empty())
                && (model.starts_with('-') || model.chars().any(char::is_control))
            {
                return Err(ControlError::bad_request(format!(
                    "Invalid oMLX model name: {model:?}"
                )));
            }
            let config = self.manager().config().clone();
            let resolver = self.host_path_resolver.clone().unwrap_or_default();
            resolver.resolve_omlx(config.omlx_path.as_deref()).map_err(|error| {
                ControlError::new(
                    500,
                    "command_build_failed",
                    format!("Failed to prepare {agent} command: {error}"),
                )
            })?;
            let (bin, configured) = match agent {
                AgentKind::Claude => ("claude", config.claude_path.as_deref()),
                AgentKind::Codex => ("codex", config.codex_path.as_deref()),
                AgentKind::Pi => ("pi", config.pi_path.as_deref()),
                AgentKind::Vibe => ("vibe", config.vibe_path.as_deref()),
                AgentKind::Antigravity => ("agy", config.antigravity_path.as_deref()),
            };
            resolver.resolve(bin, configured).map_err(|error| {
                ControlError::new(
                    500,
                    "command_build_failed",
                    format!("Failed to prepare {agent} command: {error}"),
                )
            })?;
        }
        let (repos, all) = self.repos_and_worktrees();
        let context = params
            .caller_worktree
            .clone()
            .or(params.cwd_fallback.clone())
            .unwrap_or_else(|| self.caller.context_path().to_owned());
        let repo = resolve::repo(&repos, &all, params.repo.as_deref(), Some(&context))?.clone();

        // Which machine: only a plain new worktree of a repository git can
        // clone can go to a host, where it is made by that machine's own git.
        let plain = from_pr.is_none() && from_issue.is_none();
        let can_go_to_host = plain && !params.omlx && repo.can_have_host_worktrees();
        if let Want::Host(machine) = &want
            && !can_go_to_host
        {
            if !repo.can_have_host_worktrees() {
                return Err(not_on_host(&repo, machine));
            }
            return Err(ControlError::bad_request(format!(
                "Only a plain new worktree of a Git repository can be made on {machine}: not one from a pull request or an issue."
            )));
        }
        let mut want = if can_go_to_host { want } else { Want::Here };
        // An existing bookmark is where a jj workspace starts, not what it has
        // out, and so it is on a host.
        let bookmark = params.branch.as_deref().map(str::trim).filter(|branch| {
            params.use_existing_branch && repo.vcs_type == VcsType::Jj && !branch.is_empty()
        });
        let mut start_from = None;
        if let Some(bookmark) = bookmark.filter(|_| want != Want::Here) {
            let tools = {
                let manager = self.manager();
                tempest_core::pr::Tools::new(manager.config(), manager.resolver())
            };
            let start = StartOnHost::of_bookmark(&tools, &repo.path, bookmark);
            // No host could start from one that was not pushed.
            if want == Want::Auto && !start.is_pushed {
                want = Want::Here;
            }
            start_from = Some(start.branch);
        }
        let allowed = self.manager().repo_settings(&repo.path).automatic_hosts.unwrap_or_default();
        let (placed, host_repo, unsure) = self.place_worktree(&repo, &want, &allowed)?;
        let reservation = crate::placement::ReservationGuard::new(&self.paths, placed.reservation);
        if let Placement::Host { machine, because } = placed.placement {
            let host_repo = host_repo.ok_or_else(|| {
                ControlError::new(
                    500,
                    "placement_failed",
                    format!("No clone of {} is kept on {machine}", one_line(&repo.name)),
                )
            })?;
            return self.create_host_worktree(
                &repo,
                &machine,
                &host_repo,
                because,
                &allowed,
                &name,
                start_from,
                params,
                reservation,
            );
        }
        let busy_note = match &placed.placement {
            Placement::Here { busy: Some(busy @ BusyHere { because, .. }) } => {
                Some(match allowed.mode {
                    AutomaticHostsMode::Any => format!(
                        "This Mac is busy ({because}), but no SSH host that takes new worktrees and keeps a clone of {} {}, so it was made here.",
                        one_line(&repo.name),
                        busy.no_room()
                    ),
                    AutomaticHostsMode::Selected => format!(
                        "This Mac is busy ({because}), but no SSH host that the settings of {} allow, that takes new worktrees and that keeps a clone of it {}, so it was made here.",
                        one_line(&repo.name),
                        busy.no_room()
                    ),
                    AutomaticHostsMode::ThisMac => format!(
                        "This Mac is busy ({because}), but the settings of {} keep its work on this Mac, so it was made here.",
                        one_line(&repo.name)
                    ),
                })
            }
            _ => None,
        };
        let busy_note = busy_note.map(|note| match unsure.is_empty() {
            true => note,
            false => format!(
                "{note} Whether a clone is kept could not be told of {}, which may have room.",
                unsure.join(", ")
            ),
        });

        let mut linked_issue = None;
        let mut pr_url = None;
        let mut default_issue_prompt = None;
        let prompt = params.prompt.filter(|p| !p.trim().is_empty());

        let mut created = if let Some(pr_spec) = from_pr {
            if !name.is_empty() && !tempest_core::worktree::is_valid_worktree_name(&name) {
                return Err(ControlError::bad_request("Worktree name contains invalid characters"));
            }
            let (slug, number) = tempest_core::pr::review::parse_review_target(&pr_spec)
                .ok_or_else(|| {
                    ControlError::bad_request(format!(
                        "Invalid pull request reference '{pr_spec}'. Expected a number, owner/repo#n, or GitHub PR URL."
                    ))
                })?;
            let manager = self.manager();
            let tools = tempest_core::pr::Tools::new(manager.config(), manager.resolver());
            let review = tempest_core::pr::review::fetch_review_branch(
                &tools,
                Path::new(&repo.path),
                slug.as_deref(),
                number,
            )
            .map_err(|error| ControlError::new(400, "workspace_create_failed", error))?;
            if !review.url.is_empty() {
                pr_url = Some(review.url.clone());
            }
            // Noninteractive PR checkout (CLI / MCP) skips the repository's
            // prepare script so untrusted PR code is never executed without
            // explicit interactive user approval.
            manager
                .create_worktree_from_pr(
                    &repo.id,
                    (!name.is_empty()).then_some(name.as_str()),
                    &review,
                    tempest_core::worktree::CreateWorktreeOptions {
                        prepare: tempest_core::worktree::PreparePolicy::Skip,
                    },
                )
                .map_err(|error| ControlError::new(400, "workspace_create_failed", error.0))?
        } else if let Some(issue_spec) = from_issue {
            let trackers = self.trackers.clone();
            let manager = self.manager();
            let settings = manager.repo_settings(&repo.path);
            let issue_ref = tempest_core::issue::parse_any_issue_target(&issue_spec, || {
                tempest_linear::provider::tracker_of(&trackers, &settings)
            })
            .ok_or_else(|| {
                ControlError::bad_request(format!(
                    "Invalid issue reference '{issue_spec}'. Expected a number, owner/repo#n, GitHub issue URL, or an issue in Linear or ptrack: its ID (TEM-9, linear:TEM-9 or ptrack:TEM-9) or URL."
                ))
            })?;
            let detail = match issue_ref.source.tracker() {
                None => {
                    let tools = tempest_core::pr::Tools::new(manager.config(), manager.resolver());
                    let provider = tempest_core::issue::GithubIssueProvider::new(tools);
                    tempest_core::issue::IssueProvider::fetch_issue(
                        &provider,
                        Path::new(&repo.path),
                        &issue_ref,
                    )
                }
                Some(tracker) => tempest_core::issue::IssueProvider::fetch_issue(
                    &trackers[tracker],
                    Path::new(&repo.path),
                    &issue_ref,
                ),
            }
            .map_err(|error| ControlError::new(400, "workspace_create_failed", error))?;
            // Only for an agent that is given the issue to work on.
            let images = detail
                .source
                .tracker()
                .filter(|_| params.agent.is_some() && prompt.is_none())
                .map(|tracker| trackers[tracker].client().download_images(&detail))
                .unwrap_or_default();
            let mut created = manager
                .create_worktree_from_issue(
                    &repo.id,
                    (!name.is_empty()).then_some(name.as_str()),
                    params.branch.as_deref(),
                    &detail,
                )
                .map_err(|error| ControlError::new(400, "workspace_create_failed", error.0))?;
            if let (Some(tracker), Some(identifier)) =
                (detail.source.tracker(), detail.identifier.as_deref())
            {
                let config = settings.tracker_config(tracker).cloned().unwrap_or_default();
                let target = config.effective_in_progress_status();
                if config.should_move_to_in_progress()
                    && let Err(error) = trackers[tracker]
                        .client()
                        .on_server_of(&detail.url)
                        .update_issue_state_by_name(identifier, target)
                {
                    created.warnings.push(format!(
                        "Could not move {tracker} issue {identifier} to \"{target}\": {error}"
                    ));
                }
            }
            let images = images.save(
                Path::new(&created.worktree.path),
                params.agent.and_then(AgentKind::sees_attached_images_only),
            );
            created.warnings.extend(images.warning(detail.source.display_name(), &detail.label()));
            default_issue_prompt = Some(tempest_core::issue::issue_agent_prompt(&detail, &images));
            linked_issue = Some(detail.to_linked());
            created
        } else {
            self.manager()
                .create_worktree(
                    &repo.id,
                    &name,
                    params.branch.as_deref(),
                    params.use_existing_branch,
                )
                .map_err(|error| ControlError::new(400, "workspace_create_failed", error.0))?
        };
        reservation.attach(&created.worktree.path);

        // Titled before any agent starts in it, so the app reads the title
        // when the agent's terminal makes it look. The worktree exists
        // whether or not the title could be saved.
        let mut title_note = None;
        if let Some(title) = params.title.as_deref() {
            let by = self.title_source();
            match self.manager().set_worktree_title(&created.worktree.id, Some(title), by) {
                Ok(outcome) => created.worktree.title = outcome.title().map(str::to_owned),
                Err(error) => {
                    title_note = Some(format!(
                        "The worktree was created, but its title could not be saved: {error}"
                    ))
                }
            }
        }

        let prompt = prompt.or(default_issue_prompt);
        let launched = match params.agent {
            Some(agent) => self
                .launch(LaunchAgentParams {
                    agent: Some(agent),
                    prompt,
                    worktree: Some(created.worktree.path.clone()),
                    cwd_fallback: None,
                    model: params.model,
                    effort: params.effort,
                    plan_mode: params.plan_mode,
                    omlx: params.omlx,
                    label: params.label,
                    focus: params.focus,
                    notify_on_complete: params.notify_on_complete,
                    from_agent_id: params.from_agent_id,
                    no_header: params.no_header,
                    ..Default::default()
                })
                .map(Some),
            None => Ok(None),
        };
        // The worktree is there either way, and its caller has to hear where.
        let (agent, launch_error, agent_may_be_running) = match launched {
            Ok(agent) => (agent, None, false),
            Err(error) => (None, Some(error.message), error.agent_may_be_running),
        };
        Ok(CreateWorktreeResult {
            worktree: Self::worktree_info(&repo, &created.worktree, &[]),
            worktree_include: created.include_report,
            prepare_script_error: created.prepare_error,
            prepare_script_skipped: created.prepare_skipped,
            warnings: created.warnings,
            issue: linked_issue,
            pr_url,
            title_note,
            agent,
            launch_error,
            agent_may_be_running,
            machine: None,
            placement: busy_note,
        })
    }

    /// Decide which machine a new worktree of `repo` is made on, and
    /// reserve its room there. With a host, also the clone kept there that
    /// it is to be a worktree of. Only the hosts `allowed` are chosen; one
    /// asked for by name need not be. Last come the hosts that were not chosen as
    /// they could not say whether they keep one.
    fn place_worktree(
        &mut self,
        repo: &SourceRepo,
        want: &Want,
        allowed: &AutomaticHosts,
    ) -> Result<(Placed, Option<hosts::HostRepo>, Vec<String>), ControlError> {
        let host_folders = hosts::HostFolders::load(&self.paths);
        let config = self.manager().config().placement.clone().unwrap_or_default();
        let origin = match want {
            Want::Here => None,
            _ => self.manager().origin_url(&repo.path),
        };
        let ask = |machine: &str| {
            let runner =
                crate::placement::HcRunner { client: self.hc.clone(), machine: machine.to_owned() };
            tempest_core::host_worktrees::clone_to_use(
                &runner,
                &host_folders,
                machine,
                &repo.path,
                origin.as_deref(),
            )
        };
        let mut named = None;
        if let Want::Host(machine) = want {
            self.check_host_reachable(machine)?;
            named = ask(machine).map_err(|error| {
                ControlError::new(
                    503,
                    "host_unreachable",
                    format!("{machine} could not be asked about its clone: {error}"),
                )
            })?;
            if named.is_none() {
                return Err(ControlError::new(
                    400,
                    "host_repo_missing",
                    format!(
                        "{machine} keeps no clone of {}. Make one worktree of it there from New Worktree in Tempest first (it clones the repository there).",
                        one_line(&repo.name)
                    ),
                ));
            }
        }
        // The clone each host was chosen for. One that cannot be told about is no
        // reason to choose its host.
        let found = std::cell::RefCell::new(std::collections::BTreeMap::new());
        let unsure = std::cell::RefCell::new(Vec::new());
        let placed = crate::placement::place_new_worktree(
            &self.hc,
            &self.paths,
            &config,
            &host_folders,
            allowed,
            want,
            &|machine| {
                let clone = ask(machine).unwrap_or_else(|_| {
                    unsure.borrow_mut().push(one_line(machine));
                    None
                });
                found.borrow_mut().insert(machine.to_owned(), clone);
                clone.is_some()
            },
        );
        let chosen = |machine: &str| found.borrow().get(machine).copied().flatten();
        let host_repo = named.or_else(|| placed.placement.machine().and_then(chosen)).cloned();
        Ok((placed, host_repo, unsure.take()))
    }

    /// Refuse a host asked for by name that herdr-core does not know or
    /// cannot reach now.
    fn check_host_reachable(&self, machine: &str) -> Result<(), ControlError> {
        let machines = self.hc.machines().map_err(hc_error)?;
        let Some(known) = machines.iter().find(|known| known.name == machine) else {
            return Err(ControlError::not_found(
                "host_not_found",
                format!("There is no SSH host called {machine} (Settings → SSH Hosts)."),
            ));
        };
        if !known.is_connected() {
            return Err(ControlError::new(
                503,
                "host_unreachable",
                format!("{machine} is out of reach."),
            ));
        }
        Ok(())
    }

    /// Make a new worktree in the clone of `repo` kept on `machine`, run
    /// the prepare script there, and start the agent asked for in it.
    /// `because` is why this Mac was too busy for it, or `None` if the host was
    /// asked for by name, which need not be one of those `allowed`.
    #[allow(clippy::too_many_arguments)]
    fn create_host_worktree(
        &mut self,
        repo: &SourceRepo,
        machine: &str,
        host_repo: &hosts::HostRepo,
        because: Option<String>,
        allowed: &AutomaticHosts,
        name: &str,
        start_from: Option<String>,
        params: CreateWorktreeParams,
        reservation: crate::placement::ReservationGuard,
    ) -> Result<CreateWorktreeResult, ControlError> {
        if !tempest_core::worktree::is_valid_worktree_name(name) {
            return Err(ControlError::bad_request("Worktree name contains invalid characters"));
        }
        let prepare = self.manager().repo_settings(&repo.path).prepare_script;
        let branch = params.branch.clone().filter(|branch| !branch.trim().is_empty());
        let is_jj = repo.vcs_type == VcsType::Jj;
        let runner =
            crate::placement::HcRunner { client: self.hc.clone(), machine: machine.to_owned() };
        let failed = |error| ControlError::new(400, "workspace_create_failed", error);
        // Only someone who named the host says that a clone which has another
        // remote now is still the right one.
        let accepted = match because {
            Some(_) => {
                let ours = self.manager().origin_url(&repo.path);
                let ours = ours.as_deref();
                tempest_core::host_worktrees::probe_same_clone(&runner, host_repo, ours)
                    .map(Some)
                    .map_err(failed)?
            }
            None => None,
        };
        let started = tempest_core::host_worktrees::start_worktree(
            &runner,
            &tempest_core::host_worktrees::StartHostWorktree {
                repo: Some(host_repo.path.clone()),
                accepted,
                origin: None,
                name: name.to_owned(),
                branch: branch.filter(|_| start_from.is_none()),
                use_existing_branch: params.use_existing_branch && start_from.is_none(),
                start_from,
                prepare_script: Some(prepare),
                skip_list: false,
            },
        )
        .map_err(failed)?;
        let path = hosts::host_path(machine, &started.created.path).ok_or_else(|| {
            ControlError::new(
                500,
                "workspace_create_failed",
                format!(
                    "{machine} made the worktree at a path Tempest cannot use: {}",
                    started.created.path
                ),
            )
        })?;
        reservation.attach(&path);

        let mut warnings = started.created.warnings.clone();
        if let Some(base) = &started.created.base {
            warnings.push(format!(
                "It starts from {base} on {machine}: commits not pushed from this Mac are not in it."
            ));
        }
        if is_jj {
            warnings.push(format!(
                "It is a plain Git worktree on {machine}, not a jj workspace: use git in it."
            ));
        }
        if let Some(error) = &started.list_error {
            warnings.push(format!(
                "It was made, but {machine} could not list its worktrees afterwards: {error}"
            ));
        }
        let title_note = params.title.as_ref().map(|_| {
            "Titles are not kept for worktrees on SSH hosts yet; it is listed by its name."
                .to_owned()
        });
        let placement = Some(match &because {
            Some(because) => format!("This Mac is busy ({because}), so it was made on {machine}."),
            None if allowed.allows(machine) => format!("It was made on {machine}, as asked."),
            None => format!(
                "It was made on {machine}, as asked, though the settings of {} keep automatic placement from using that host.",
                one_line(&repo.name)
            ),
        });
        let prompt = params
            .prompt
            .filter(|prompt| !prompt.trim().is_empty())
            .map(|prompt| tempest_core::host_worktrees::prompt_on_host(repo.vcs_type, prompt));
        let launched = match params.agent {
            Some(agent) => self
                .launch(LaunchAgentParams {
                    agent: Some(agent),
                    prompt,
                    worktree: Some(path.clone()),
                    cwd_fallback: None,
                    model: params.model,
                    effort: params.effort,
                    plan_mode: params.plan_mode,
                    label: params.label,
                    focus: params.focus,
                    notify_on_complete: params.notify_on_complete,
                    from_agent_id: params.from_agent_id,
                    no_header: params.no_header,
                    ..Default::default()
                })
                .map(Some),
            None => Ok(None),
        };
        // The worktree is there either way, and its caller has to hear where.
        let (agent, launch_error, agent_may_be_running) = match launched {
            Ok(agent) => (agent, None, false),
            Err(error) => (None, Some(error.message), error.agent_may_be_running),
        };
        Ok(CreateWorktreeResult {
            worktree: WorktreeInfo {
                id: path.clone(),
                name: name.to_owned(),
                path,
                repo_id: repo.id.clone(),
                repo_name: repo.name.clone(),
                repo_path: repo.path.clone(),
                title: None,
                activity_state: "none".to_owned(),
                status: "idle".to_owned(),
            },
            worktree_include: None,
            prepare_script_error: started.prepare_error,
            prepare_script_skipped: false,
            warnings,
            issue: None,
            pr_url: None,
            title_note,
            agent,
            launch_error,
            agent_may_be_running,
            machine: Some(machine.to_owned()),
            placement,
        })
    }

    /// Whose title a caller's is: an agent's from an agent's tab, and
    /// otherwise the user's own.
    fn title_source(&self) -> TitleSource {
        if self.serving_agent || self.caller.agent_id.is_some() {
            TitleSource::Agent
        } else {
            TitleSource::User
        }
    }

    /// Give a worktree (the caller's, unless one is named) a title to be
    /// shown by in the sidebar, or with nothing take it away. An agent's
    /// title does not replace one the user chose.
    pub fn set_worktree_title(
        &mut self,
        worktree: Option<&str>,
        title: Option<&str>,
    ) -> Result<SetWorktreeTitleResult, ControlError> {
        if let Some(host) = &self.caller.host {
            return Err(ControlError::new(
                400,
                "unsupported_on_host",
                format!(
                    "set_worktree_title is not supported on SSH host '{}': folders on this host are not managed Tempest worktrees.",
                    host.machine
                ),
            ));
        }
        let (repos, all) = self.repos_and_worktrees();
        let context = self.caller.context_path().to_owned();
        let mut worktree = resolve::worktree(&repos, &all, worktree, Some(&context))?.clone();
        let by = self.title_source();
        let outcome = self
            .manager()
            .set_worktree_title(&worktree.id, title, by)
            .map_err(|error| ControlError::new(500, "title_save_failed", error.0))?;
        let (changed, note) = match outcome {
            TitleOutcome::Set { title, changed } => {
                worktree.title = title;
                (changed, None)
            }
            TitleOutcome::KeptUsers(kept) => {
                let note = format!(
                    "The user named this worktree “{kept}” themselves, so that title was kept. There is no need to try again."
                );
                worktree.title = Some(kept);
                (false, Some(note))
            }
        };
        // The app reads the titles again when a terminal of its own says so;
        // without one it notices at its next look at the worktrees.
        if changed && let Some(terminal) = &self.caller.hc_terminal {
            let labels = BTreeMap::from([(labels::TITLED.to_owned(), now_ms().to_string())]);
            let _ = self.hc.label(terminal, &labels);
        }
        let agents = self.all_agents().unwrap_or_default();
        let repo = repos
            .iter()
            .find(|repo| repo.path == worktree.repo_path)
            .ok_or_else(|| ControlError::not_found("repo_not_found", "Repository not found"))?;
        Ok(SetWorktreeTitleResult {
            worktree: Self::worktree_info(repo, &worktree, &agents),
            changed,
            note,
        })
    }

    /// The terminal of the app's that the caller runs in. Codex starts its
    /// MCP servers without the variables that name it, so failing those it
    /// is the terminal this process descends from.
    fn own_terminal(&self) -> Result<Option<HcTerminal>, ControlError> {
        let ours = BTreeMap::from([(labels::OWNER.to_owned(), "1".to_owned())]);
        let mut here = self.hc.list(&ours).map_err(hc_error)?;
        here.retain(|terminal| terminal.is_live() && !terminal.address.contains('/'));
        let named = here.iter().position(|terminal| match &self.caller.hc_terminal {
            Some(address) => terminal.address == *address,
            None => {
                self.caller.agent_id.is_some()
                    && terminal.labels.get(labels::TERMINAL) == self.caller.agent_id.as_ref()
            }
        });
        let found = named.or_else(|| {
            let line = tempest_hc::ancestry(std::process::id());
            here.iter().position(|terminal| terminal.pid.is_some_and(|pid| line.contains(&pid)))
        });
        Ok(found.map(|index| here.swap_remove(index)))
    }

    /// Whether the agent that asks was started with `refuse_bypass`. It has
    /// Tempest's tools without being asked about them, so what it starts with
    /// them must not have less to ask than it has itself.
    pub(crate) fn caller_refuses_bypass(&self) -> Result<bool, ControlError> {
        let own = self.own_terminal()?;
        Ok(own.is_some_and(|own| own.labels.contains_key(labels::REFUSE_BYPASS)))
    }

    /// Ask the app to archive the worktree the caller works in. Nothing is
    /// archived while other tabs there are busy or it has changes that are
    /// not committed, until asked again with those confirmed, once an answer
    /// has named them. The app decides (see `tempest_core::archive_request`):
    /// this asks and waits.
    pub fn archive_worktree(
        &mut self,
        confirm_busy: bool,
        discard_changes: bool,
    ) -> Result<ArchiveWorktreeResult, ControlError> {
        // A folder on a host is archived for an agent that runs there.
        if self.caller.host.is_none() {
            self.ensure_not_on_host("archive_worktree")?;
        }
        let Some(terminal) = self.own_terminal()? else {
            return Err(ControlError::new(
                400,
                "not_in_a_tab",
                "Only an agent running in one of Tempest's tabs can archive its worktree. Nothing was archived.",
            ));
        };
        let request = ArchiveRequest::new(confirm_busy, discard_changes, now_ms());
        let label = |name: &str, value: String| {
            self.hc.label(&terminal.address, &BTreeMap::from([(name.to_owned(), value)]))
        };
        label(labels::ARCHIVE, to_label(&request)).map_err(hc_error)?;
        let deadline = Instant::now() + self.app_wait;
        let verdict = loop {
            match self.hc.get(&terminal.address) {
                Ok(now) if now.is_live() => {
                    let answer = now.labels.get(labels::ARCHIVE_ANSWER);
                    let answer = answer.and_then(|label| from_label::<ArchiveAnswer>(label));
                    if let Some(answer) = answer.filter(|answer| answer.id == request.id) {
                        break Some(answer.verdict);
                    }
                }
                // Ended with the rest of the worktree's.
                Ok(_) => break Some(ArchiveVerdict::Archiving),
                Err(error) if error.kind() == Some("not_found") => {
                    break Some(ArchiveVerdict::Archiving);
                }
                Err(error) => return Err(hc_error(error)),
            }
            if Instant::now() >= deadline {
                break None;
            }
            std::thread::sleep(self.poll.min(Duration::from_millis(100)));
        };
        // Taken back, unless another call has asked since: that one is still
        // waiting for its own. An answer that came too late to be read stays,
        // which tells the app that nobody was told what it says.
        if let Ok(now) = self.hc.get(&terminal.address) {
            let of = |name| now.labels.get(name).map(String::as_str).unwrap_or_default();
            if from_label::<ArchiveRequest>(of(labels::ARCHIVE)) == Some(request) {
                let _ = label(labels::ARCHIVE, String::new());
            }
            if verdict.is_some()
                && from_label::<ArchiveAnswer>(of(labels::ARCHIVE_ANSWER))
                    .is_some_and(|answer| answer.id == request.id)
            {
                let _ = label(labels::ARCHIVE_ANSWER, String::new());
            }
        }
        // An app from before secrets were hidden in an answer can have given this one:
        // what this worktree's path tells to be one is known here too.
        let here = self.caller.worktree_path.as_deref().unwrap_or_default();
        let there = self.caller.host.as_ref().map_or("", |host| &host.folder);
        match verdict {
            Some(ArchiveVerdict::Archiving) => Ok(ArchiveWorktreeResult {
                archiving: true,
                busy_tabs: Vec::new(),
                uncommitted_changes: false,
                submodule_commits: false,
                note: "Tempest is archiving this worktree. Its tabs, this one included, end now."
                    .to_owned(),
            }),
            Some(ArchiveVerdict::Unconfirmed {
                busy_tabs,
                more_busy_tabs,
                uncommitted_changes,
                changes_unknown,
                submodule_commits,
            }) => {
                let beside = [here, there, changes_unknown.as_deref().unwrap_or_default()];
                let told = BusyTab::secrets_in(&busy_tabs, &beside);
                let minutes = REPORT_LIFETIME.as_secs() / 60;
                let mut needed = Vec::new();
                if !busy_tabs.is_empty() {
                    let more = match more_busy_tabs {
                        0 => String::new(),
                        more => format!(
                            " ({more} more are not listed: later answers list them, once these are confirmed)"
                        ),
                    };
                    needed.push(format!("Other tabs in this worktree are busy{more}."));
                    if confirm_busy {
                        needed.push(format!(
                            "confirm_busy did not count for them: it counts only for tabs Tempest has listed for you and not found idle since, until {minutes} minutes after its last answer or until it is started again."
                        ));
                    }
                }
                if uncommitted_changes {
                    needed.push(match changes_unknown {
                        None => "This worktree has changes that are not committed, which archiving deletes.".to_owned(),
                        Some(error) => {
                            let error = clean_message_with_secrets(&error, told.values());
                            let error = error.trim();
                            format!(
                                "Whether this worktree has changes that are not committed could not be told ({error}). Archiving deletes any it has."
                            )
                        }
                    });
                }
                if submodule_commits {
                    needed.push("A submodule or other repository in this worktree has, or may have, commits or stashes that are on no remote branch, which archiving deletes. Pushing them keeps them.".to_owned());
                }
                let loses = uncommitted_changes || submodule_commits;
                if loses && discard_changes {
                    needed.push(format!(
                        "discard_changes did not count: it counts only once Tempest has told you so and not found otherwise since, until {minutes} minutes after its last answer or until it is started again."
                    ));
                }
                // Those given already are needed again.
                let flags: Vec<&str> = [
                    (confirm_busy || !busy_tabs.is_empty(), "confirm_busy=true"),
                    (discard_changes || loses, "discard_changes=true"),
                ]
                .into_iter()
                .filter_map(|(needed, flag)| needed.then_some(flag))
                .collect();
                let note = format!(
                    "Nothing was archived. {} Unless the user has already agreed to that, ask them. Then call archive_worktree again with {}, within {minutes} minutes: later, or for anything else that gets in the way, you are told again first.",
                    needed.join(" "),
                    flags.join(" and "),
                );
                Ok(ArchiveWorktreeResult {
                    archiving: false,
                    busy_tabs: busy_tabs.iter().map(|tab| tab.without_secrets(&told)).collect(),
                    uncommitted_changes,
                    submodule_commits,
                    note,
                })
            }
            Some(ArchiveVerdict::Refused { reason }) => {
                let told = SharedSecrets::told_in(&[here, there]);
                let reason = clean_message_with_secrets(&reason, told.values());
                Err(ControlError::new(
                    409,
                    "cannot_archive",
                    format!("Nothing was archived: {}", reason.trim()),
                ))
            }
            None => {
                let wanted = match &self.caller.host {
                    Some(host) => format!(
                        "has to be open on the user's Mac and connected to {} for this: ask the user to see to that.",
                        without_secrets_in_name(&host.machine)
                    ),
                    None => "has to be open for this: ask the user to open it.".to_owned(),
                };
                Err(ControlError::new(
                    503,
                    "app_not_answering",
                    format!("Tempest did not answer, so nothing was archived. The app {wanted}"),
                ))
            }
        }
    }

    // --- Multi-agent fan-out runs ---

    fn ensure_not_on_host(&self, action: &str) -> Result<(), ControlError> {
        if let Some(host) = &self.caller.host {
            return Err(ControlError::new(
                400,
                "unsupported_on_host",
                format!(
                    "{action} is not supported on SSH host '{}' folders.",
                    without_secrets_in_name(&host.machine)
                ),
            ));
        }
        if self.caller.worktree_path.as_deref().is_some_and(hosts::is_host_path) {
            return Err(ControlError::new(
                400,
                "unsupported_on_host",
                format!("{action} is not supported on SSH host folders."),
            ));
        }
        Ok(())
    }

    fn map_fan_out_error(error: FanOutError) -> ControlError {
        let code = match &error {
            FanOutError::EmptyPrompt => "invalid_request",
            FanOutError::TooFewContestants(_) => "too_few_contestants",
            FanOutError::TooManyContestants(_) => "too_many_contestants",
            FanOutError::InvalidContestant(_) => "invalid_contestant",
            FanOutError::InvalidRunName(_) => "invalid_run_name",
            FanOutError::GlobalCapExceeded { .. } => "agent_cap_exceeded",
            FanOutError::ReservationFailed(_) => "reservation_failed",
        };
        ControlError::new(400, code, error.to_string())
    }

    /// Start one prompt across two to five coding agents in sibling worktrees
    /// branched from the exact same base commit, and record the run.
    pub fn fan_out(&mut self, params: FanOutParams) -> Result<FanOutRun, ControlError> {
        self.ensure_not_on_host("Fan-out runs")?;

        let (repos, all_worktrees) = self.repos_and_worktrees();
        let context = self.caller.context_path().to_owned();
        let repo =
            resolve::repo(&repos, &all_worktrees, params.repo.as_deref(), Some(&context))?.clone();

        // Which machines: automatic, this Mac, or one host by name. Only a
        // repository git can clone can have contestants on a host.
        let want = crate::placement::parse_want(params.place.as_deref());
        if let Want::Host(machine) = &want {
            if !repo.can_have_host_worktrees() {
                return Err(not_on_host(&repo, machine));
            }
            self.check_host_reachable(machine)?;
        }
        let want = if repo.can_have_host_worktrees() { want } else { Want::Here };

        let max_concurrent_agents = self.manager().config().max_concurrent_agents;
        let mut existing_worktrees: Vec<String> =
            self.manager().worktrees(&repo.id).into_iter().map(|wt| wt.name).collect();
        let mut existing_branches = self.manager().branches(&repo.id);

        // Validate prompt, contestant count, and name collisions before acquiring
        // the cross-process reservation lock (the authoritative live-agent count
        // is sampled INSIDE `reserve_agent_slots` while the lock is held).
        let plan_with = |worktrees: &[String], branches: &[String]| {
            plan_run(
                &params.prompt,
                params.name.as_deref(),
                params.base.clone(),
                params.contestants.clone(),
                worktrees,
                branches,
                0,
                max_concurrent_agents,
            )
            .map_err(Self::map_fan_out_error)
        };
        let mut plan = plan_with(&existing_worktrees, &existing_branches)?;

        // Fail before side effects if `fan-out-runs.json` is corrupt.
        FanOutStore::load_strict(&self.paths).map_err(|error| {
            ControlError::new(
                500,
                "run_store_corrupt",
                format!("Cannot start fan-out run: {error}"),
            )
        })?;

        let current_worktree = resolve::worktree_for_path(&all_worktrees, &context)
            .filter(|wt| wt.repo_path == repo.path)
            .map(|wt| PathBuf::from(&wt.path));
        let resolved_base = self
            .manager()
            .resolve_base(&repo.id, &plan.base, current_worktree.as_deref())
            .map_err(|error| ControlError::new(400, "invalid_base", error.0))?;

        // Each contestant goes where there is room: this Mac until it is
        // busy, then a host that the repository's settings allow and that has
        // the base commit; or all of them where the caller asked. A host asked
        // for is checked, and the names taken there avoided, before any
        // agent's slot is held.
        let hc = self.hc.clone();
        let paths = self.paths.clone();
        let placement_config = self.manager().config().placement.clone().unwrap_or_default();
        let origin = self.manager().origin_url(&repo.path);
        let settings = self.manager().repo_settings(&repo.path);
        let prepare_script = settings.prepare_script;
        let placer = crate::placement::ContestantPlacer::new(
            &hc,
            &paths,
            placement_config,
            settings.automatic_hosts.unwrap_or_default(),
            &repo.path,
            origin,
            &resolved_base.commit,
        )
        .wanting(want);
        let refused = |refusal: crate::placement::PlaceRefusal| {
            ControlError::new(refusal.status, refusal.code, refusal.message)
        };
        placer.check().map_err(refused)?;
        if let Some(taken) = placer.taken_names().map_err(refused)? {
            existing_worktrees.extend(taken.worktrees);
            existing_branches.extend(taken.branches);
            plan = plan_with(&existing_worktrees, &existing_branches)?;
        }

        let mut reservation =
            reserve_agent_slots(&self.paths, plan.contestants.len(), max_concurrent_agents, || {
                self.active_agent_count().map_err(|err| err.message)
            })
            .map_err(Self::map_fan_out_error)?;

        let run_id = uuid::Uuid::new_v4().to_string();
        let created_at_ms = now_ms();
        let mut run = FanOutRun {
            id: run_id,
            name: plan.run_name,
            repo_id: repo.id.clone(),
            repo_path: repo.path.clone(),
            repo_name: repo.name.clone(),
            prompt: plan.prompt.clone(),
            base_label: resolved_base.label,
            base_commit: resolved_base.commit.clone(),
            created_at_ms,
            kept_worktree_path: None,
            contestants: Vec::with_capacity(plan.contestants.len()),
        };

        // What was said of each contestant that may be running although its launch failed.
        let total_contestants = plan.contestants.len();
        let mut unsure: Vec<String> = Vec::new();
        let mut run_secrets = tempest_core::redact::CollectedSecrets::default();
        // Keep un-cross-redacted contestant errors in memory so re-redacting
        // after a later contestant reveals a longer overlapping secret always
        // runs against the original text instead of partially-masked text.
        let mut raw_contestant_errors: Vec<(Option<String>, Option<String>)> =
            Vec::with_capacity(total_contestants);
        let mut contestant_may_be_running: Vec<bool> = Vec::with_capacity(total_contestants);
        for (idx, planned) in plan.contestants.into_iter().enumerate() {
            reservation.touch();
            let created = match placer.create(
                &planned.worktree_name,
                &planned.branch_name,
                &prepare_script,
                || {
                    self.manager()
                        .create_worktree_at(
                            &repo.id,
                            &planned.worktree_name,
                            &planned.branch_name,
                            &resolved_base.commit,
                        )
                        .map_err(|error| error.0)
                },
            ) {
                Ok(created) => created,
                Err(error) => {
                    let (_, create_secrets) = clean_message_with_secrets_collecting(&error, &[]);
                    run_secrets.merge_from(create_secrets);
                    let note = if !run.contestants.is_empty() {
                        run.redact_secrets_from_raw(&raw_contestant_errors, &run_secrets);
                        unsure =
                            run.uncertain_launch_warnings(&contestant_may_be_running, &run_secrets);
                        match FanOutStore::checkpoint_run(&self.paths, run.clone(), false) {
                            Ok(_) => format!(
                                " (run {} saved with {} earlier contestant(s))",
                                run.id,
                                run.contestants.len()
                            ),
                            Err(save_err) => format!(
                                " ({} earlier contestant(s) were created, and saving run {} failed: {save_err})",
                                run.contestants.len(),
                                run.id
                            ),
                        }
                    } else {
                        String::new()
                    };
                    // As in `cut_short_message`, for the note that follows.
                    let reason =
                        tempest_core::redact::without_secrets_in_plain_output_with_known_and_extra(
                            &error,
                            &[],
                            &run_secrets,
                        );
                    return Err(cut_short(
                        400,
                        "workspace_create_failed",
                        format!("{reason}{note}"),
                        &unsure,
                    ));
                }
            };

            run_secrets.merge_from(created.prepare_secrets.clone());

            let prompt = created.prompt(repo.vcs_type, &plan.prompt);
            let launched = self.launch(LaunchAgentParams {
                agent: Some(planned.spec.agent),
                prompt: Some(prompt),
                worktree: Some(created.worktree_path.clone()),
                cwd_fallback: None,
                model: planned.spec.model.clone(),
                effort: planned.spec.effort.clone(),
                plan_mode: false,
                label: Some(planned.tab_label.clone()),
                focus: false,
                from_agent_id: params.from_agent_id.clone(),
                no_header: params.no_header,
                ..Default::default()
            });
            reservation.consume_one();

            let (agent_id, raw_launch_error, agent_may_be_running) = match launched {
                Ok(result) => (Some(result.id), None, false),
                Err(mut error) => {
                    run_secrets.merge_from(error.take_collected_secrets());
                    let (_, msg_secrets) =
                        tempest_core::redact::without_secrets_in_output_collecting(&error.message);
                    run_secrets.merge_from(msg_secrets);
                    (None, Some(error.message), error.agent_may_be_running)
                }
            };

            raw_contestant_errors.push((created.prepare_error.clone(), raw_launch_error.clone()));
            contestant_may_be_running.push(agent_may_be_running);
            let contestant = FanOutContestant {
                id: uuid::Uuid::new_v4().to_string(),
                agent: planned.spec.agent,
                model: planned.spec.model,
                effort: planned.spec.effort,
                worktree_id: created.worktree_id,
                worktree_name: created.worktree_name,
                worktree_path: created.worktree_path,
                branch_name: planned.branch_name,
                worktree_identity: created.identity,
                host_repo: created.host_repo,
                agent_id,
                prepare_error: created.prepare_error,
                launch_error: raw_launch_error,
                worktree_include: created.include_report,
            };

            let is_initial = run.contestants.is_empty();
            run.contestants.push(contestant);
            run.redact_secrets_from_raw(&raw_contestant_errors, &run_secrets);
            unsure = run.uncertain_launch_warnings(&contestant_may_be_running, &run_secrets);
            let is_final = idx + 1 == total_contestants;
            let to_checkpoint =
                if is_final { run.clone() } else { run.without_contestant_errors() };
            if let Err(save_err) =
                FanOutStore::checkpoint_run(&self.paths, to_checkpoint, is_initial)
            {
                return Err(cut_short(
                    500,
                    "run_persist_failed",
                    format!(
                        "Launched {} contestant(s) for run {}, but failed to save run record: {save_err}",
                        run.contestants.len(),
                        run.id
                    ),
                    &unsure,
                ));
            }
        }

        reservation.release();
        Ok(to_show(run))
    }

    /// List recorded fan-out runs, optionally filtered by repository.
    pub fn fan_out_runs(&mut self, repo: Option<&str>) -> Result<Vec<FanOutRun>, ControlError> {
        self.ensure_not_on_host("Listing fan-out runs")?;
        let only = match repo.map(str::trim).filter(|r| !r.is_empty()) {
            Some(spec) => {
                let (repos, all) = self.repos_and_worktrees();
                Some(resolve::repo(&repos, &all, Some(spec), None)?.id.clone())
            }
            None => None,
        };
        let store = FanOutStore::load(&self.paths);
        Ok(store
            .runs
            .into_iter()
            .filter(|run| only.as_ref().is_none_or(|id| run.repo_id == *id))
            .map(to_show)
            .collect())
    }

    /// Look up one recorded fan-out run by id.
    pub fn fan_out_run(&mut self, id: &str) -> Result<FanOutRun, ControlError> {
        self.ensure_not_on_host("Viewing fan-out runs")?;
        let id = id.trim();
        let store = FanOutStore::load(&self.paths);
        store.find(id).cloned().map(to_show).ok_or_else(|| {
            ControlError::not_found("run_not_found", format!("Fan-out run not found: {id}"))
        })
    }

    // --- Agents ---

    /// The agents of one worktree: the one named, or else the caller's.
    /// With `all`, or when the caller is in no worktree, every agent.
    pub fn agents(
        &mut self,
        worktree: Option<&str>,
        all: bool,
    ) -> Result<Vec<AgentInfo>, ControlError> {
        if let Some(host) = self.caller.host.clone() {
            self.ensure_host_agent_control_enabled()?;
            let agents = self.all_agents()?;
            let only = if all {
                None
            } else if let Some(spec) = worktree.map(str::trim).filter(|s| !s.is_empty()) {
                let target = if let Some((machine, remote)) = hosts::parse_host_path(spec) {
                    if machine != host.machine {
                        return Err(ControlError::new(
                            400,
                            "cross_host_unsupported",
                            format!(
                                "Cannot list agents on host '{machine}' from SSH host '{}'",
                                host.machine
                            ),
                        ));
                    }
                    let trimmed =
                        if remote.len() > 1 { remote.trim_end_matches('/') } else { remote };
                    hosts::host_path(&host.machine, trimmed)
                } else if spec.starts_with('/') {
                    let trimmed = if spec.len() > 1 { spec.trim_end_matches('/') } else { spec };
                    hosts::host_path(&host.machine, trimmed)
                } else {
                    agents
                        .iter()
                        .map(Agent::worktree_path)
                        .find(|path| worktree_name_from_path(path).as_deref() == Some(spec))
                        .or_else(|| {
                            (worktree_name_from_path(&host.folder).as_deref() == Some(spec))
                                .then(|| hosts::host_path(&host.machine, &host.folder))
                                .flatten()
                        })
                };
                match target {
                    Some(path) => Some(path),
                    None => {
                        return Err(ControlError::not_found(
                            "workspace_not_found",
                            format!("Folder not found on SSH host '{}': {spec}", host.machine),
                        ));
                    }
                }
            } else {
                self.caller
                    .worktree_path
                    .clone()
                    .filter(|path| hosts::is_host_path(path))
                    .or_else(|| hosts::host_path(&host.machine, &host.folder))
            };
            return Ok(agents
                .iter()
                .filter(|agent| only.as_ref().is_none_or(|path| agent.worktree_path() == *path))
                .map(|agent| self.info(agent, &[]))
                .collect());
        }
        let (repos, worktrees) = self.repos_and_worktrees();
        let only = if all {
            None
        } else if let Some(spec) = worktree {
            let context = self.caller.context_path().to_owned();
            Some(resolve::worktree(&repos, &worktrees, Some(spec), Some(&context))?.path.clone())
        } else {
            resolve::worktree_for_path(&worktrees, self.caller.context_path())
                .map(|worktree| worktree.path.clone())
        };
        Ok(self
            .all_agents()?
            .iter()
            .filter(|agent| only.as_ref().is_none_or(|path| agent.worktree_path() == *path))
            .map(|agent| self.info(agent, &worktrees))
            .collect())
    }

    /// Ask the app to show a page beside the caller's terminal. False if
    /// there is no terminal to ask through, so the caller can show it
    /// some other way.
    pub fn show_page(&self, file: &std::path::Path) -> bool {
        let Some(terminal) = &self.caller.hc_terminal else {
            return false;
        };
        let value = if self.is_on_host() {
            // On an SSH host, send only the validated UUID (never a file path)
            // so the Mac fetches the rendered page from this host safely. Fail
            // closed if the counter lock cannot be acquired or the current
            // label cannot be read, so concurrent updates or clock rollbacks
            // never silently publish a regressed counter.
            let Some(stem) = file.file_stem().and_then(|s| s.to_str()) else {
                return false;
            };
            let Some(pages_dir) = file.parent() else {
                return false;
            };
            if std::fs::create_dir_all(pages_dir).is_err() {
                return false;
            }
            let lock_path = pages_dir.join(".show.lock");
            let mut opts = std::fs::OpenOptions::new();
            opts.create(true).truncate(false).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let Ok(lock_file) = opts.open(&lock_path) else {
                return false;
            };
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut locked = false;
            while Instant::now() < deadline {
                if lock_file.try_lock().is_ok() {
                    locked = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            if !locked {
                return false;
            }
            let Ok(current) = self.hc.get(terminal) else {
                return false;
            };
            let prev = current
                .labels
                .get(labels::SHOW)
                .and_then(|raw| tempest_core::host_helpers::parse_remote_show_label(raw))
                .map_or(0, |(counter, _)| counter);
            let counter = crate::time::now_ms().max(prev.saturating_add(1));
            let Some(formatted) = format_remote_show_label(counter, stem) else {
                return false;
            };
            let labels = BTreeMap::from([(labels::SHOW.to_owned(), formatted)]);
            let ok = self.hc.label(terminal, &labels).is_ok();
            drop(lock_file);
            return ok;
        } else {
            // The app acts on a change of this label; the time makes showing
            // the same page again a change.
            format!("{}:{}", crate::time::now_ms(), file.display())
        };
        let labels = BTreeMap::from([(labels::SHOW.to_owned(), value)]);
        self.hc.label(terminal, &labels).is_ok()
    }

    pub fn whoami(&mut self) -> Result<WhoamiResult, ControlError> {
        self.ensure_host_agent_control_enabled()?;
        if let Some(host) = self.caller.host.clone() {
            let agent = match self.caller.agent_id.clone() {
                Some(id) => self.find_agent(&id).ok().flatten(),
                None => None,
            };
            let Some(agent) = agent else {
                let path = self
                    .caller
                    .worktree_path
                    .clone()
                    .or_else(|| hosts::host_path(&host.machine, &host.folder));
                let name = path.as_deref().and_then(worktree_name_from_path);
                return Ok(WhoamiResult {
                    agent_id: self.caller.agent_id.clone(),
                    worktree_path: path,
                    worktree_name: name,
                    ..Default::default()
                });
            };
            let info = self.info(&agent, &[]);
            return Ok(WhoamiResult {
                agent_id: Some(info.id),
                kind: Some(info.kind),
                label: Some(info.label),
                worktree_path: Some(info.worktree_path),
                worktree_id: None,
                worktree_name: info.worktree_name,
                repo_id: None,
                parent_agent_id: info.parent_agent_id,
                last_sender_agent_id: info.last_sender_agent_id,
                activity_state: Some(info.activity_state),
                activity_capabilities: Some(info.activity_capabilities),
            });
        }
        let (repos, worktrees) = self.repos_and_worktrees();
        let here = resolve::worktree_for_path(&worktrees, self.caller.context_path());
        let repo_id = |worktree: Option<&Worktree>| {
            let worktree = worktree?;
            repos.iter().find(|repo| repo.path == worktree.repo_path).map(|repo| repo.id.clone())
        };
        let agent = match self.caller.agent_id.clone() {
            Some(id) => self.find_agent(&id).ok().flatten(),
            None => None,
        };
        let Some(agent) = agent else {
            return Ok(WhoamiResult {
                agent_id: self.caller.agent_id.clone(),
                worktree_path: here
                    .map(|worktree| worktree.path.clone())
                    .or(self.caller.worktree_path.clone()),
                worktree_id: here.map(|worktree| worktree.id.clone()),
                worktree_name: here.map(|worktree| worktree.name.clone()),
                repo_id: repo_id(here),
                ..Default::default()
            });
        };
        let info = self.info(&agent, &worktrees);
        let worktree = worktrees.iter().find(|worktree| worktree.path == info.worktree_path);
        Ok(WhoamiResult {
            agent_id: Some(info.id),
            kind: Some(info.kind),
            label: Some(info.label),
            worktree_path: Some(info.worktree_path),
            worktree_id: info.worktree_id,
            worktree_name: info.worktree_name,
            repo_id: repo_id(worktree),
            parent_agent_id: info.parent_agent_id,
            last_sender_agent_id: info.last_sender_agent_id,
            activity_state: Some(info.activity_state),
            activity_capabilities: Some(info.activity_capabilities),
        })
    }

    fn build_command(
        &mut self,
        agent: AgentKind,
        params: &LaunchParams,
    ) -> Result<AgentCommand, ControlError> {
        let config = self.manager().config().clone();
        let resolver = self.host_path_resolver.clone().unwrap_or_default();
        let keychain = MacKeychain::from_env()
            .map_err(|error| ControlError::new(500, "KEYCHAIN_CONFIG", error.to_string()))?;
        let probe = |codex: &Path, hooks: &str, cwd: &str| {
            probe_codex_hook_trust(codex, hooks, cwd, resolver.search_path())
        };
        let launcher = AgentLauncher {
            hook_binary: self.hook_binary.as_deref(),
            mcp_binary: self.mcp_binary.as_deref(),
            secrets: Some(&keychain),
            codex_trust: Some(&probe),
            codex_config: Some(&tempest_core::agents::codex_config),
            ..AgentLauncher::new(&config, &resolver, &self.paths)
        };
        match agent {
            AgentKind::Claude => launcher.claude(params),
            AgentKind::Codex => launcher.codex(params),
            AgentKind::Pi => launcher.pi(params),
            AgentKind::Antigravity => launcher.antigravity(params),
            AgentKind::Vibe => launcher.vibe(params),
        }
        .map_err(|error| {
            if let ResolveError::Bypass(why) = &error {
                return ControlError::new(409, "bypass_refused", why.clone());
            }
            ControlError::new(
                500,
                "command_build_failed",
                format!("Failed to prepare {agent} command: {error}"),
            )
        })
    }

    fn build_host_command(
        &self,
        agent: AgentKind,
        params: &LaunchParams,
    ) -> Result<AgentCommand, ControlError> {
        // Never inherit `--dangerously-skip-permissions` when the Mac did not
        // supply explicit host agent arguments.
        let mut config = AppConfig { claude_args: Vec::new(), ..AppConfig::default() };
        if let Some(args) = &self.host_agent_args {
            args.apply_to(&mut config);
        }
        config.mcp_tools =
            Some(self.mcp_tools_override.clone().unwrap_or_else(McpToolConfig::all_disabled));
        config.change_review = Some(self.host_change_review);
        let resolver = self.host_path_resolver.clone().unwrap_or_default();
        let probe = |codex: &Path, hooks: &str, cwd: &str| {
            probe_codex_hook_trust(codex, hooks, cwd, resolver.search_path())
        };
        let runtime_paths = Paths::new(self.paths.root().join("runtime"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::create_dir_all(runtime_paths.root());
            let _ =
                std::fs::set_permissions(self.paths.root(), std::fs::Permissions::from_mode(0o700));
            let _ = std::fs::set_permissions(
                runtime_paths.root(),
                std::fs::Permissions::from_mode(0o700),
            );
        }
        let bin_dir = self.mcp_binary.as_deref().and_then(Path::parent);
        let launcher = AgentLauncher {
            hook_binary: self.hook_binary.as_deref(),
            mcp_binary: self.mcp_binary.as_deref(),
            secrets: None,
            codex_trust: Some(&probe),
            use_posix_login_shell: true,
            prepend_path: bin_dir,
            ..AgentLauncher::new(&config, &resolver, &runtime_paths)
        };
        match agent {
            AgentKind::Claude => launcher.claude(params),
            AgentKind::Codex => launcher.codex(params),
            AgentKind::Pi => launcher.pi(params),
            AgentKind::Antigravity => launcher.antigravity(params),
            AgentKind::Vibe => launcher.vibe(params),
        }
        .map_err(|error| {
            ControlError::new(
                500,
                "command_build_failed",
                format!("Failed to prepare {agent} command on host: {error}"),
            )
        })
    }

    fn launch_on_host(
        &mut self,
        host: HostContext,
        agent: AgentKind,
        params: LaunchAgentParams,
    ) -> Result<LaunchAgentResult, ControlError> {
        self.ensure_host_agent_control_enabled()?;
        let remote_dir = match params.worktree.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            None => host.folder.clone(),
            Some(spec) => {
                if let Some((machine, path)) = hosts::parse_host_path(spec) {
                    if machine != host.machine {
                        return Err(ControlError::new(
                            400,
                            "cross_host_unsupported",
                            format!(
                                "Cannot launch an agent on host '{machine}' from SSH host '{}'.",
                                host.machine
                            ),
                        ));
                    }
                    path.to_owned()
                } else if spec.starts_with('/') {
                    spec.to_owned()
                } else {
                    return Err(ControlError::not_found(
                        "workspace_not_found",
                        format!(
                            "On SSH host '{}', specify an absolute directory path on this host or omit worktree to launch in the current folder: {spec}",
                            host.machine
                        ),
                    ));
                }
            }
        };
        let remote_dir = if remote_dir.len() > 1 {
            remote_dir.trim_end_matches('/').to_owned()
        } else {
            remote_dir
        };
        if !Path::new(&remote_dir).is_dir() {
            return Err(ControlError::not_found(
                "workspace_not_found",
                format!("Directory does not exist on SSH host '{}': {remote_dir}", host.machine),
            ));
        }
        let worktree_path = hosts::host_path(&host.machine, &remote_dir)
            .ok_or_else(|| ControlError::bad_request(format!("Invalid host path: {remote_dir}")))?;
        let worktree_name = worktree_name_from_path(&remote_dir);

        let sender = self.sender(params.from_agent_id.as_deref())?;
        let prompt = params.prompt.filter(|prompt| !prompt.trim().is_empty());
        let header = sender.as_ref().filter(|_| prompt.is_some() && !params.no_header);
        let mcp_hint = self.mcp_hint && agent != AgentKind::Pi;
        let prompt = match (&prompt, header) {
            (Some(prompt), Some(sender)) => {
                Some(launch_prompt_with_header(prompt, sender, mcp_hint))
            }
            _ => prompt,
        };

        let terminal_id = uuid::Uuid::new_v4().to_string();
        let label = params
            .label
            .map(|label| label.trim().to_owned())
            .filter(|label| !label.is_empty())
            .unwrap_or_else(|| {
                if params.omlx { agent.omlx_label() } else { agent.default_label().to_owned() }
            });
        let parent = sender.as_ref().map(|sender| sender.id.clone());

        let mut env =
            terminal_context_env(&terminal_id, &worktree_path, None, None, agent.as_str());
        if let Some(name) = &worktree_name {
            env.insert("TEMPEST_WORKTREE_NAME".into(), name.clone());
            env.insert("TEMPEST_WORKSPACE_NAME".into(), name.clone());
        }
        env.insert("TEMPEST_PARENT_AGENT_ID".into(), parent.clone().unwrap_or_default());
        env.insert(HOST_MACHINE_ENV.into(), host.machine);
        env.insert(HOST_FOLDER_ENV.into(), remote_dir.clone());
        // Never copy the parent's `TEMPEST_BROWSER_TOKEN` into a host-launched
        // child process (it may target another directory and always has a new
        // terminal ID; only Tempest on the Mac may mint browser capabilities).
        env.insert(tempest_core::browser::protocol::BROWSER_TOKEN_ENV.into(), String::new());
        if let Some(tools) = &self.mcp_tools_override
            && let Ok(text) = serde_json::to_string(tools)
        {
            env.insert(MCP_TOOLS_ENV.into(), text);
        }
        if let Some(args) = &self.host_agent_args
            && let Ok(text) = serde_json::to_string(args)
        {
            env.insert(HOST_AGENT_ARGS_ENV.into(), text);
        }
        env.insert(CHANGE_REVIEW_ENV.into(), self.host_change_review.key().into());
        let mut mcp_env: BTreeMap<String, String> = env
            .iter()
            .filter(|(k, _)| k.starts_with("TEMPEST_"))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if let Ok(session) = std::env::var("TEMPEST_HC_SESSION")
            && !session.trim().is_empty()
        {
            mcp_env.insert("TEMPEST_HC_SESSION".into(), session);
        }
        let command = self.build_host_command(
            agent,
            &LaunchParams {
                worktree_path: remote_dir.clone(),
                terminal_id: Some(terminal_id.clone()),
                plan_mode: params.plan_mode,
                prompt,
                model: params.model,
                effort: params.effort,
                mcp_env,
                use_omlx: params.omlx,
                ..Default::default()
            },
        )?;
        let hooks_active = agent != AgentKind::Pi && command.hooks_active;
        env.extend([
            ("TERM".to_owned(), "xterm-256color".to_owned()),
            ("COLORTERM".to_owned(), "truecolor".to_owned()),
            ("TERM_PROGRAM".to_owned(), "tempest".to_owned()),
            ("TERM_PROGRAM_VERSION".to_owned(), env!("CARGO_PKG_VERSION").to_owned()),
        ]);
        env.extend(command.env);

        let mut terminal_labels = BTreeMap::from([
            (labels::OWNER.to_owned(), "1".to_owned()),
            (labels::TERMINAL.to_owned(), terminal_id.clone()),
            (labels::WORKTREE.to_owned(), worktree_path.clone()),
            (labels::KIND.to_owned(), agent.to_string()),
            (labels::LABEL.to_owned(), label.clone()),
            (labels::HOOKS.to_owned(), if hooks_active { "1" } else { "0" }.to_owned()),
        ]);
        let notify_on_complete = params.notify_on_complete.unwrap_or(true);
        let optional = [
            (labels::HOOKS_REASON, command.hooks_disabled_reason.clone()),
            (labels::PARENT, parent.clone()),
            (labels::FOCUS, params.focus.then(|| "1".to_owned())),
            (labels::NOTIFY_ON_COMPLETE, (!notify_on_complete).then(|| "0".to_owned())),
            (labels::SCHEDULE, params.schedule_id.clone()),
            (labels::SCHEDULE_RUN, params.schedule_run_id.clone()),
            (labels::OMLX, params.omlx.then(|| "1".to_owned())),
        ];
        for (name, value) in optional {
            if let Some(value) = value {
                terminal_labels.insert(name.to_owned(), value);
            }
        }

        let launch_secrets = env_secret_values(&env);
        let terminal = self
            .hc
            .run(RunParams {
                argv: command.command,
                cwd: Some(remote_dir),
                env,
                labels: terminal_labels,
                cols: COLS,
                rows: ROWS,
                on: None,
            })
            .map_err(|error| run_error(error, &terminal_id, None, &launch_secrets))?;

        Ok(LaunchAgentResult {
            id: terminal_id,
            kind: agent,
            label,
            worktree_path,
            worktree_id: None,
            worktree_name,
            pid: terminal.pid,
            parent_agent_id: parent,
            activity_capabilities: ActivityCapabilities::of(
                agent,
                Some(hooks_active),
                command.hooks_disabled_reason.as_deref(),
            ),
            header_attached: header.is_some(),
            notify_on_complete,
            omlx: false,
        })
    }

    /// What the repository of a folder on a machine is kept with here: Git
    /// when none here is known to be the same.
    fn vcs_here_of(
        &self,
        folders: &hosts::HostFolders,
        machine: &str,
        folder: &str,
        worktree_path: &str,
    ) -> VcsType {
        let is_jj = |repo: &hosts::HostRepo| {
            let local = repo.local_repo.as_deref().map(Path::new);
            local.is_some_and(|local| {
                tempest_core::vcs::detect_vcs_type(local).is_ok_and(|vcs| vcs == VcsType::Jj)
            })
        };
        let jj: Vec<String> = folders
            .repos
            .iter()
            .filter(|repo| repo.machine == machine && is_jj(repo))
            .map(|repo| repo.path.clone())
            .collect();
        if jj.is_empty() {
            return VcsType::Git;
        }
        let main = match folders.repo_of(worktree_path) {
            Some(repo) => Some(repo.path.clone()),
            // Only the app writes down a worktree that was made, once it sees it.
            None => {
                let runner = crate::placement::HcRunner {
                    client: self.hc.clone(),
                    machine: machine.to_owned(),
                };
                let probe = tempest_core::host_worktrees::probe_repo(&runner, folder);
                probe.ok().flatten().and_then(|probe| {
                    tempest_core::host_worktrees::kept_main(&runner, &jj, &probe.main).ok()
                })
            }
        };
        match main.is_some_and(|main| jj.contains(&main)) {
            true => VcsType::Jj,
            false => VcsType::Git,
        }
    }

    /// Start an agent from this Mac in a folder on an SSH host, as the app
    /// does when a tab is opened there: with the hooks and MCP tools the
    /// helpers there allow, and Keychain variables only where the user
    /// allowed them for that host's exact address.
    fn launch_on_machine(
        &mut self,
        machine: &str,
        folder: &str,
        agent: AgentKind,
        params: LaunchAgentParams,
        may_start: &dyn Fn(&str) -> Result<(), ControlError>,
    ) -> Result<LaunchAgentResult, ControlError> {
        if params.refuse_bypass {
            return Err(cannot_check_on_host());
        }
        if params.omlx {
            return Err(ControlError::new(
                400,
                "unsupported_option",
                "oMLX local models are only available on this Mac, not on SSH hosts",
            ));
        }
        let folder = if folder.len() > 1 { folder.trim_end_matches('/') } else { folder };
        let worktree_path = hosts::host_path(machine, folder)
            .ok_or_else(|| ControlError::bad_request(format!("Invalid host path: {folder}")))?;
        let machines = self.hc.machines().map_err(hc_error)?;
        let Some(live) = machines.iter().find(|known| known.name == machine) else {
            return Err(ControlError::not_found(
                "host_not_found",
                format!("There is no SSH host called {machine} (Settings → SSH Hosts)."),
            ));
        };
        if !live.is_connected() {
            return Err(ControlError::new(
                503,
                "host_unreachable",
                format!("{machine} is out of reach."),
            ));
        }
        let host_folders = hosts::HostFolders::load(&self.paths);
        let forward_keys = host_folders.forward_keys_for(machine, &live.target);
        let keychain = if forward_keys {
            Some(MacKeychain::from_env().map_err(|error| {
                ControlError::new(
                    500,
                    "keychain_unavailable",
                    format!("Invalid Keychain configuration: {error}"),
                )
            })?)
        } else {
            None
        };
        let folder_name = worktree_name_from_path(folder).unwrap_or_else(|| folder.to_owned());

        let sender = self.sender(params.from_agent_id.as_deref())?;
        let prompt = params.prompt.filter(|prompt| !prompt.trim().is_empty());
        let prompt = prompt.map(|prompt| {
            let vcs = self.vcs_here_of(&host_folders, machine, folder, &worktree_path);
            tempest_core::host_worktrees::prompt_on_host(vcs, prompt)
        });
        let header = sender.as_ref().filter(|_| prompt.is_some() && !params.no_header);
        let mcp_hint = self.mcp_hint && agent != AgentKind::Pi;
        let prompt = match (&prompt, header) {
            (Some(prompt), Some(sender)) => {
                Some(launch_prompt_with_header(prompt, sender, mcp_hint))
            }
            _ => prompt,
        };

        let terminal_id = uuid::Uuid::new_v4().to_string();
        let config = self.manager().config().clone();
        let request = crate::host_launch::HostAgentLaunchRequest {
            machine,
            remote_folder: folder,
            remote_cwd: folder,
            worktree_path: &worktree_path,
            folder_name: &folder_name,
            terminal_id: &terminal_id,
            kind: agent.as_str(),
            resume: false,
            session_id: None,
            require_exact_session: false,
            expected_session_sha256: None,
            prompt: prompt.as_deref(),
            config: &config,
            forward_keys,
            secrets: keychain.as_ref().map(|k| k as &dyn tempest_core::secrets::SecretStore),
            known_helpers: None,
        };
        let mut launch_secrets = configured_agent_secrets(
            &config,
            agent,
            keychain.as_ref().map(|k| k as &dyn tempest_core::secrets::SecretStore),
        );
        let failed = |error: String| {
            let (msg, secrets) = clean_message_with_secrets_collecting(&error, &launch_secrets);
            ControlError::new(500, "host_launch_failed", msg).with_collected_secrets(secrets)
        };
        let (prepared, prompt_to_save) = crate::host_launch::prepare_host_agent_launch_unsaved(
            &self.hc,
            &request,
            &crate::host_launch::HostAgentOptions {
                model: params.model.as_deref(),
                effort: params.effort.as_deref(),
                plan_mode: params.plan_mode,
                use_omlx: false,
                approved_target: Some(&live.target),
            },
        )
        .map_err(&failed)?;
        let command = prepared.command;
        let hooks_active = agent != AgentKind::Pi && command.hooks_active;
        let label = params
            .label
            .map(|label| label.trim().to_owned())
            .filter(|label| !label.is_empty())
            .unwrap_or_else(|| agent.default_label().to_owned());
        let parent = sender.as_ref().map(|sender| sender.id.clone());

        let mut env = command.env;
        env.insert("TEMPEST_PARENT_AGENT_ID".into(), parent.clone().unwrap_or_default());
        env.extend(self.host_env.clone());
        // Only the app mints browser capabilities for host terminals.
        env.insert(tempest_core::browser::protocol::BROWSER_TOKEN_ENV.into(), String::new());
        for secret in env_secret_values(&env) {
            if !launch_secrets.iter().any(|existing| existing == &secret) {
                launch_secrets.push(secret);
            }
        }
        let failed = |error: String| {
            let (msg, secrets) = clean_message_with_secrets_collecting(&error, &launch_secrets);
            ControlError::new(500, "host_launch_failed", msg).with_collected_secrets(secrets)
        };

        let mut terminal_labels = BTreeMap::from([
            (labels::OWNER.to_owned(), "1".to_owned()),
            (labels::TERMINAL.to_owned(), terminal_id.clone()),
            (labels::WORKTREE.to_owned(), worktree_path.clone()),
            (labels::KIND.to_owned(), agent.to_string()),
            (labels::LABEL.to_owned(), label.clone()),
            (labels::HOOKS.to_owned(), if hooks_active { "1" } else { "0" }.to_owned()),
        ]);
        let notify_on_complete = params.notify_on_complete.unwrap_or(true);
        let optional = [
            (labels::HOOKS_REASON, command.hooks_disabled_reason.clone()),
            (labels::PARENT, parent.clone()),
            (labels::FOCUS, params.focus.then(|| "1".to_owned())),
            (labels::NOTIFY_ON_COMPLETE, (!notify_on_complete).then(|| "0".to_owned())),
            (labels::SCHEDULE, params.schedule_id.clone()),
            (labels::SCHEDULE_RUN, params.schedule_run_id.clone()),
            (labels::OMLX, params.omlx.then(|| "1".to_owned())),
        ];
        for (name, value) in optional {
            if let Some(value) = value {
                terminal_labels.insert(name.to_owned(), value);
            }
        }
        let mut saved_prompt = None;
        if let Some(prompt) = prompt_to_save {
            // Asked before too, so that it is not written into another project.
            may_start(&worktree_path)?;
            saved_prompt = Some(prompt.save().map_err(failed)?);
        }
        if let Err(refused) = may_start(&worktree_path) {
            if let Some(prompt) = saved_prompt {
                prompt.remove();
            }
            return Err(refused);
        }
        let terminal = self
            .hc
            .run(RunParams {
                argv: command.command,
                cwd: Some(folder.to_owned()),
                env,
                labels: terminal_labels,
                cols: COLS,
                rows: ROWS,
                on: Some(machine.to_owned()),
            })
            .map_err(|error| run_error(error, &terminal_id, Some(machine), &launch_secrets))?;

        Ok(LaunchAgentResult {
            id: terminal_id,
            kind: agent,
            label,
            worktree_path,
            worktree_id: None,
            worktree_name: Some(folder_name),
            pid: terminal.pid,
            parent_agent_id: parent,
            activity_capabilities: ActivityCapabilities::of(
                agent,
                Some(hooks_active),
                command.hooks_disabled_reason.as_deref(),
            ),
            header_attached: header.is_some(),
            notify_on_complete,
            omlx: false,
        })
    }

    /// [`Self::launch`] from this Mac in the folder at `worktree_path` on an SSH
    /// host. That path is taken as it is, where `launch` leaves out the spaces
    /// around the one it is given: a folder's name can end in one, and without
    /// it be another's. `params.worktree` is not looked at.
    ///
    /// Preparing a launch takes a while, in which something else can be put
    /// there. So `may_start` is asked about that path once all else is done, and
    /// its error keeps the agent from being started. If the prompt has to be
    /// saved in a file there, it is asked before that as well, and the file is
    /// taken away if the answer has changed by the time it is written.
    pub fn launch_in_host_worktree(
        &mut self,
        worktree_path: &str,
        params: LaunchAgentParams,
        may_start: &dyn Fn(&str) -> Result<(), ControlError>,
    ) -> Result<LaunchAgentResult, ControlError> {
        let agent = Self::agent_to_launch(&params)?;
        let (machine, folder) = hosts::parse_host_path(worktree_path).ok_or_else(|| {
            ControlError::bad_request(format!("{worktree_path} is not on an SSH host"))
        })?;
        self.launch_on_machine(machine, folder, agent, params, may_start)
    }

    /// The agent `params` ask for, unless it cannot do what they ask of it.
    fn agent_to_launch(params: &LaunchAgentParams) -> Result<AgentKind, ControlError> {
        let Some(agent) = params.agent else {
            return Err(ControlError::new(
                400,
                "invalid_agent",
                "Unsupported agent. Expected one of: claude, codex, pi, antigravity, vibe",
            ));
        };
        if params.plan_mode && agent != AgentKind::Claude {
            return Err(ControlError::new(
                400,
                "unsupported_option",
                format!("--plan-mode is only supported for claude (not {agent})"),
            ));
        }
        if params.omlx && !agent.supports_omlx() {
            return Err(ControlError::new(
                400,
                "unsupported_option",
                format!("--omlx is not supported for {agent} (supported: claude, codex, pi, vibe)"),
            ));
        }
        Ok(agent)
    }

    /// Start an agent in a new terminal. The app, if it is open, gives the
    /// terminal a tab when it hears of it.
    pub fn launch(
        &mut self,
        mut params: LaunchAgentParams,
    ) -> Result<LaunchAgentResult, ControlError> {
        let agent = Self::agent_to_launch(&params)?;
        params.refuse_bypass |= self.caller_refuses_bypass()?;
        let folder = params.worktree.as_deref().map(str::trim);
        if params.refuse_bypass
            && (self.caller.host.is_some() || folder.is_some_and(hosts::is_host_path))
        {
            return Err(cannot_check_on_host());
        }
        if let Some(host) = self.caller.host.clone() {
            if params.omlx {
                return Err(ControlError::new(
                    400,
                    "unsupported_option",
                    "oMLX local models are only available on this Mac, not on SSH hosts",
                ));
            }
            return self.launch_on_host(host, agent, params);
        }
        if let Some((machine, folder)) = params
            .worktree
            .as_deref()
            .map(str::trim)
            .and_then(hosts::parse_host_path)
            .map(|(machine, folder)| (machine.to_owned(), folder.to_owned()))
        {
            return self.launch_on_machine(&machine, &folder, agent, params, &|_| Ok(()));
        }
        let (repos, worktrees) = self.repos_and_worktrees();
        let context =
            params.cwd_fallback.clone().unwrap_or_else(|| self.caller.context_path().to_owned());
        let worktree =
            resolve::worktree(&repos, &worktrees, params.worktree.as_deref(), Some(&context))?
                .clone();
        // Hold a shared per-worktree launch lock across `hc.run` so any
        // concurrent Keep archive holding the exclusive archive lock refuses
        // this launch cleanly, and any Keep archive starting after us waits
        // until our terminal is registered in herdr-core.
        let _launch_lock = tempest_core::fan_out::try_acquire_worktree_launch_lock(
            &self.paths,
            &worktree.path,
        )
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::WouldBlock {
                ControlError::new(
                    409,
                    "worktree_archiving",
                    format!(
                        "Cannot launch an agent in {}: this worktree is currently being deleted.",
                        worktree.name
                    ),
                )
            } else {
                ControlError::new(
                    500,
                    "archive_lock_failed",
                    format!("Could not verify archive lock for {}: {error}", worktree.name),
                )
            }
        })?;
        if !std::path::Path::new(&worktree.path).is_dir() {
            return Err(ControlError::new(
                404,
                "worktree_not_found",
                format!("Worktree directory no longer exists: {}", worktree.path),
            ));
        }
        let repo = repos.iter().find(|repo| repo.path == worktree.repo_path);

        let sender = self.sender(params.from_agent_id.as_deref())?;
        let prompt = params.prompt.filter(|prompt| !prompt.trim().is_empty());
        let header = sender.as_ref().filter(|_| prompt.is_some() && !params.no_header);
        let mcp_hint = self.mcp_hint && agent != AgentKind::Pi;
        let prompt = match (&prompt, header) {
            (Some(prompt), Some(sender)) => {
                Some(launch_prompt_with_header(prompt, sender, mcp_hint))
            }
            _ => prompt,
        };

        let terminal_id = uuid::Uuid::new_v4().to_string();
        let label = params
            .label
            .map(|label| label.trim().to_owned())
            .filter(|label| !label.is_empty())
            .unwrap_or_else(|| {
                if params.omlx { agent.omlx_label() } else { agent.default_label().to_owned() }
            });
        let parent = sender.as_ref().map(|sender| sender.id.clone());

        let mut env = terminal_context_env(
            &terminal_id,
            &worktree.path,
            Some((&worktree.id, &worktree.name)),
            repo.map(|repo| repo.id.as_str()),
            agent.as_str(),
        );
        env.insert("TEMPEST_PARENT_AGENT_ID".into(), parent.clone().unwrap_or_default());
        // So the `tempest` command line inside finds the same data.
        env.insert("TEMPEST_CONFIG_DIR".into(), self.paths.root().to_string_lossy().into_owned());
        let session = self.hc_session.clone().unwrap_or_else(tempest_hc::session_name);
        env.insert("TEMPEST_HC_SESSION".into(), session);
        let mcp_env: BTreeMap<String, String> = env
            .iter()
            .filter(|(k, _)| k.starts_with("TEMPEST_"))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let command = self.build_command(
            agent,
            &LaunchParams {
                worktree_path: worktree.path.clone(),
                terminal_id: Some(terminal_id.clone()),
                plan_mode: params.plan_mode,
                permission_mode: params.permission_mode,
                refuse_bypass: params.refuse_bypass,
                prompt,
                model: params.model,
                effort: params.effort,
                mcp_env,
                use_omlx: params.omlx,
                ..Default::default()
            },
        )?;
        // Pi has no hooks to speak of, whatever was injected.
        let hooks_active = agent != AgentKind::Pi && command.hooks_active;
        env.extend([
            ("TERM".to_owned(), "xterm-256color".to_owned()),
            ("COLORTERM".to_owned(), "truecolor".to_owned()),
            // As tempest2 names itself to programs, and with our version.
            ("TERM_PROGRAM".to_owned(), "tempest".to_owned()),
            ("TERM_PROGRAM_VERSION".to_owned(), env!("CARGO_PKG_VERSION").to_owned()),
        ]);
        env.extend(command.env);

        let mut terminal_labels = BTreeMap::from([
            (labels::OWNER.to_owned(), "1".to_owned()),
            (labels::TERMINAL.to_owned(), terminal_id.clone()),
            (labels::WORKTREE.to_owned(), worktree.path.clone()),
            (labels::KIND.to_owned(), agent.to_string()),
            (labels::LABEL.to_owned(), label.clone()),
            (labels::HOOKS.to_owned(), if hooks_active { "1" } else { "0" }.to_owned()),
        ]);
        let notify_on_complete = params.notify_on_complete.unwrap_or(true);
        let optional = [
            (labels::HOOKS_REASON, command.hooks_disabled_reason.clone()),
            (labels::PARENT, parent.clone()),
            (labels::FOCUS, params.focus.then(|| "1".to_owned())),
            (labels::NOTIFY_ON_COMPLETE, (!notify_on_complete).then(|| "0".to_owned())),
            (labels::SCHEDULE, params.schedule_id.clone()),
            (labels::SCHEDULE_RUN, params.schedule_run_id.clone()),
            (labels::OMLX, params.omlx.then(|| "1".to_owned())),
            (labels::REFUSE_BYPASS, params.refuse_bypass.then(|| "1".to_owned())),
            (labels::REQUEST, params.request_id.clone()),
        ];
        for (name, value) in optional {
            if let Some(value) = value {
                terminal_labels.insert(name.to_owned(), value);
            }
        }

        let launch_secrets = env_secret_values(&env);
        let terminal = self
            .hc
            .run(RunParams {
                argv: command.command,
                cwd: Some(worktree.path.clone()),
                env,
                labels: terminal_labels,
                cols: COLS,
                rows: ROWS,
                on: None,
            })
            .map_err(|error| run_error(error, &terminal_id, None, &launch_secrets))?;

        Ok(LaunchAgentResult {
            id: terminal_id,
            kind: agent,
            label,
            worktree_path: worktree.path,
            worktree_id: Some(worktree.id),
            worktree_name: Some(worktree.name),
            pid: terminal.pid,
            parent_agent_id: parent,
            activity_capabilities: ActivityCapabilities::of(
                agent,
                Some(hooks_active),
                command.hooks_disabled_reason.as_deref(),
            ),
            header_attached: header.is_some(),
            notify_on_complete,
            omlx: params.omlx,
        })
    }

    // --- Messages ---

    /// Type a message into an agent's terminal. herdr-core waits for a
    /// person's unsent draft to clear first, and refuses an agent that is
    /// waiting at a prompt unless `now` is set.
    pub fn send(&mut self, params: SendMessageParams) -> Result<SendMessageResult, ControlError> {
        self.ensure_host_agent_control_enabled()?;
        let exact_identity = params.expected_address.is_some()
            || params.expected_worktree.is_some()
            || params.expected_kind.is_some()
            || params.expected_machine_target.is_some()
            || params.expected_machine_id.is_some()
            || params.expected_instance.is_some()
            || params.expected_created_ms.is_some();
        // When the caller did not pin `expected_machine_id`, snapshot the
        // connected machine map BEFORE discovery so we can prove the alias did
        // not switch hosts between terminal discovery and machine-ID resolution.
        let pre_machines =
            if params.expected_machine_id.is_none() { self.hc.machines().ok() } else { None };
        let target = if exact_identity {
            self.find_agent_exact(&params)?
        } else {
            self.agent(&params.target_id)?
        };
        if !target.terminal.is_live() {
            return Err(ControlError::new(
                409,
                "agent_not_running",
                format!("Agent {} is not running", target.id),
            ));
        }
        let sender = self.sender(params.from_agent_id.as_deref())?;
        if sender.as_ref().is_some_and(|sender| sender.id == target.id) {
            return Err(ControlError::bad_request("An agent cannot send a message to itself"));
        }
        let enter = params.enter.unwrap_or(true);
        let text =
            if params.raw { params.message.clone() } else { sanitize_message(&params.message) };
        if !params.raw && text.trim().is_empty() {
            return Err(ControlError::new(
                400,
                "invalid_request",
                "Message cannot be empty (pass --raw to send a bare Enter keypress)",
            ));
        }
        let header = sender.as_ref().filter(|_| !params.raw && !params.no_header);
        let mcp_hint = self.mcp_hint && target.kind != AgentKind::Pi;
        let typed = match header {
            Some(sender) => message_with_header(&text, sender, mcp_hint),
            None => text.clone(),
        };
        let address = target.terminal.address.as_str();
        let blocked = || {
            ControlError::new(
                409,
                "agent_needs_input",
                format!(
                    "Agent {} is waiting at a prompt, so the message was not typed into it. Pass --now to type it anyway (for example to answer the prompt).",
                    target.id
                ),
            )
        };

        let mut verified_remote_core_id: Option<String> = None;
        let mut remote_labeled = false;

        if address.contains('/') {
            let Some((machine_name, short_addr)) = address.split_once('/') else {
                return Err(ControlError::new(
                    409,
                    "target_changed",
                    format!("Invalid remote terminal address: {address}"),
                ));
            };
            if let Some(hook) = &self.before_machine_id_lookup_hook {
                hook();
            }
            // Always pin the resolved remote identity (whether the caller
            // supplied explicit `expected_*` fields from the UI or resolved
            // the agent by ID via CLI/MCP) so every remote send verifies BOTH
            // core identity AND exact live target terminal identity BEFORE
            // releasing any message body bytes, and routes multiline messages
            // safely through a private host file.
            let expected_core_id = if let Some(id) =
                params.expected_machine_id.clone().filter(|id| !id.is_empty())
            {
                id
            } else {
                let pre_id = pre_machines
                    .as_ref()
                    .and_then(|list| {
                        list.iter()
                            .find(|m| m.name == machine_name && m.is_connected())
                            .map(|m| m.id.clone())
                    })
                    .filter(|id| !id.is_empty());
                let post_id = machine_id_for_address(&self.hc, address).filter(|id| !id.is_empty());
                match (pre_id, post_id) {
                    (Some(pre), Some(post)) if pre == post => post,
                    (Some(_), Some(_)) => {
                        return Err(ControlError::new(
                            409,
                            "target_changed",
                            format!(
                                "SSH target for {machine_name} changed during lookup; send refused."
                            ),
                        ));
                    }
                    _ => {
                        return Err(ControlError::new(
                            409,
                            "target_changed",
                            format!(
                                "Could not verify remote host identity for {machine_name}; send refused."
                            ),
                        ));
                    }
                }
            };
            verified_remote_core_id = Some(expected_core_id.clone());
            let expected_worktree = params
                .expected_worktree
                .clone()
                .or_else(|| target.terminal.labels.get(labels::WORKTREE).cloned());
            let expected_kind = params
                .expected_kind
                .clone()
                .or_else(|| target.terminal.labels.get(labels::KIND).cloned());
            let expected_instance = params
                .expected_instance
                .clone()
                .or_else(|| target.terminal.labels.get(labels::INSTANCE).cloned());
            let expected_created_ms =
                params.expected_created_ms.or(Some(target.terminal.created_ms));

            if params.raw || !enter {
                // Raw / no-Enter exact remote write: verify bound terminal +
                // host identity BEFORE releasing any bytes, refuse unsafe
                // multiline without bracketed paste, and check transport write
                // errors (never discarding a dropped connection).
                let is_multiline = typed.contains('\n') || typed.contains('\r');
                let (sink, modes) = ModeSniffer::new();
                let (stream, bound) = self
                    .hc
                    .attach_checked(
                        address,
                        target.terminal.cols.max(1),
                        target.terminal.rows.max(1),
                        0,
                        true,
                        Box::new(sink),
                    )
                    .map_err(hc_error)?;
                let reject_bound =
                    |stream: tempest_hc::Attachment, err: ControlError| -> ControlError {
                        stream.detach();
                        err
                    };
                if !bound.is_live()
                    || bound.address != address
                    || bound.labels.get(labels::TERMINAL).map(String::as_str)
                        != Some(target.id.as_str())
                    || expected_worktree.as_deref().is_some_and(|wt| {
                        bound.labels.get(labels::WORKTREE).map(String::as_str) != Some(wt)
                    })
                    || expected_kind.as_deref().is_some_and(|k| {
                        bound.labels.get(labels::KIND).map(String::as_str) != Some(k)
                    })
                    || expected_instance.as_deref().is_some_and(|inst| {
                        bound.labels.get(labels::INSTANCE).map(String::as_str) != Some(inst)
                    })
                    || expected_created_ms.is_some_and(|ts| bound.created_ms != ts)
                {
                    return Err(reject_bound(
                        stream,
                        ControlError::new(
                            409,
                            "target_changed",
                            format!(
                                "Remote terminal identity for {} changed; send refused.",
                                target.id
                            ),
                        ),
                    ));
                }
                let Some(bound_agent) = Agent::of(bound) else {
                    return Err(reject_bound(
                        stream,
                        ControlError::new(
                            403,
                            "not_an_agent",
                            format!("Terminal {} is not a coding-agent tab", target.id),
                        ),
                    ));
                };
                if bound_agent.activity() == ActivityLabel::NeedsInput && !params.now {
                    return Err(reject_bound(stream, blocked()));
                }
                if machine_id_for_address(&self.hc, address).as_deref()
                    != Some(expected_core_id.as_str())
                {
                    return Err(reject_bound(
                        stream,
                        ControlError::new(
                            409,
                            "target_changed",
                            format!("SSH target for {machine_name} changed; send refused."),
                        ),
                    ));
                }
                if !params.raw && is_multiline {
                    let deadline = Instant::now() + Duration::from_millis(450);
                    let mut bracketed = None;
                    while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
                        let wait = if bracketed.is_some() {
                            rem.min(Duration::from_millis(80))
                        } else {
                            rem
                        };
                        match modes.recv_timeout(wait) {
                            Ok(val) => bracketed = val.or(bracketed),
                            Err(_) => break,
                        }
                    }
                    if bracketed != Some(true) {
                        return Err(reject_bound(
                            stream,
                            ControlError::new(
                                409,
                                "multiline_unsafe",
                                format!(
                                    "Agent {} does not have bracketed paste enabled, so a multiline batch cannot be submitted safely.",
                                    target.id
                                ),
                            ),
                        ));
                    }
                }
                let mut bytes = if !params.raw && is_multiline {
                    let mut out = Vec::with_capacity(typed.len() + 13);
                    out.extend_from_slice(b"\x1b[200~");
                    out.extend_from_slice(typed.as_bytes());
                    out.extend_from_slice(b"\x1b[201~");
                    out
                } else {
                    typed.clone().into_bytes()
                };
                if enter {
                    bytes.push(b'\r');
                }
                if let Err(err) = stream.write_checked(&bytes) {
                    return Err(reject_bound(stream, hc_error(err)));
                }
                if let Err(err) = self.hc.get(address) {
                    return Err(reject_bound(stream, hc_error(err)));
                }
                stream.detach();
                remote_labeled = true;
                if let Some(hook) = &self.after_remote_ack_hook {
                    hook();
                }
                if let Some(sender) = &sender {
                    self.label_remote_terminal_verified(
                        machine_name,
                        short_addr,
                        &expected_core_id,
                        &target.id,
                        expected_worktree.as_deref(),
                        expected_kind.as_deref(),
                        expected_instance.as_deref(),
                        expected_created_ms,
                        &sender.id,
                    );
                }
            } else {
                // Enforce a reasonable upper bound before transmitting over the
                // bound helper PTY channel.
                const MAX_REMOTE_MESSAGE_BYTES: usize = 2 * 1024 * 1024;
                if typed.len() > MAX_REMOTE_MESSAGE_BYTES {
                    return Err(ControlError::new(
                        400,
                        "invalid_request",
                        "Message exceeds the 2 MB limit for remote host delivery.",
                    ));
                }
                // Zero-disclosure bound-channel handshake send:
                // 1. Start an ephemeral unlabeled helper terminal with ZERO
                //    message bytes in argv/env/labels (`rm: true`, 5s self-expiry).
                // 2. Attach to that helper's bound channel, verify its nonce
                //    label, and wait for it to prove `core.id == expected_machine_id`
                //    via `READY:...;`.
                // 3. ONLY AFTER the bound channel is proven to belong to the
                //    exact remote core, release the payload onto that bound
                //    channel. Single-line messages go straight to `terminal.send`;
                //    multi-line messages are written atomically to a private
                //    `0600` file under `$HOME/.local/share/tempest/messages/` on
                //    that verified host and delivered via a guaranteed single-line
                //    pointer through `terminal.send` (preserving `draft_wait`,
                //    `blocked`, and zero early-submit even without bracketed paste).
                // 4. NEVER call `hc.kill(&helper.address)` (mutable alias/tN):
                //    unattached helpers self-expire (`rm: true`), and verified
                //    attached helpers are cancelled over their bound channel via
                //    `ABORT\n` (which also unlinks any staged message file).
                if let Some(hook) = &self.before_remote_send_hook {
                    hook();
                }
                let nonce = uuid::Uuid::new_v4().simple().to_string();
                let helper = self
                    .hc
                    .run_ephemeral(RunParams {
                        argv: vec![
                            "python3".to_owned(),
                            "-c".to_owned(),
                            REMOTE_HANDSHAKE_SEND_PYTHON.to_owned(),
                            nonce.clone(),
                        ],
                        cwd: None,
                        env: BTreeMap::new(),
                        labels: BTreeMap::from([("tempest.send-helper".to_owned(), nonce.clone())]),
                        cols: 200,
                        rows: 24,
                        on: Some(machine_name.to_owned()),
                    })
                    .map_err(hc_error)?;
                if let Some(hook) = &self.before_helper_attach_hook {
                    hook(&helper.address);
                }
                let (sink, events) = HelperSink::new();
                // On attach failure, do NOT call `hc.kill(&helper.address)`:
                // if the alias rebound after `run_ephemeral`, that mutable
                // address could refer to an unrelated terminal on the
                // replacement host. The ephemeral helper self-expires in 5s.
                let (stream, bound_helper) = self
                    .hc
                    .attach_checked(&helper.address, 200, 24, 50, true, Box::new(sink))
                    .map_err(hc_error)?;
                if bound_helper.labels.get("tempest.send-helper").map(String::as_str)
                    != Some(nonce.as_str())
                {
                    // Bound channel is NOT our helper (e.g. alias rebound to a
                    // same-address terminal on another host): detach without
                    // writing or killing anything!
                    stream.detach();
                    return Err(ControlError::new(
                        409,
                        "target_changed",
                        format!("SSH target for {machine_name} changed; send refused."),
                    ));
                }
                // Wait for our verified helper to report its local `core.id`
                // BEFORE releasing a single byte of the message payload.
                let handshake_deadline = Instant::now() + Duration::from_secs(10);
                let (verified, core_version) = loop {
                    let Some(rem) = handshake_deadline.checked_duration_since(Instant::now())
                    else {
                        let _ = stream.write_checked(b"ABORT\n");
                        stream.detach();
                        return Err(ControlError::new(
                            504,
                            "send_timeout",
                            format!("Timed out verifying remote host {machine_name} before send."),
                        ));
                    };
                    match events.recv_timeout(rem) {
                        Ok(HelperEvent::Ready { core_id, nonce: got_nonce, version }) => {
                            break (got_nonce == nonce && core_id == expected_core_id, version);
                        }
                        Ok(HelperEvent::AckErr { code, message }) => {
                            stream.detach();
                            return Err(ControlError::new(502, &code, message));
                        }
                        Ok(HelperEvent::Closed) | Err(_) => {
                            let _ = stream.write_checked(b"ABORT\n");
                            stream.detach();
                            return Err(ControlError::new(
                                502,
                                "remote_send_failed",
                                format!(
                                    "Remote host {machine_name} closed before verifying identity."
                                ),
                            ));
                        }
                        Ok(HelperEvent::AckOk) | Ok(HelperEvent::Verified) => {}
                    }
                };
                if !verified {
                    let _ = stream.write_checked(b"ABORT\n");
                    stream.detach();
                    return Err(ControlError::new(
                        409,
                        "target_changed",
                        format!("SSH target for {machine_name} changed; send refused."),
                    ));
                }
                if self.withdrawal.is_some()
                    && !tempest_hc::version_withdraws_on_hang_up(&core_version)
                {
                    let _ = stream.write_checked(b"ABORT\n");
                    stream.detach();
                    return Err(ControlError::new(
                        409,
                        "herdr_core_too_old",
                        format!(
                            "The herdr-core running on {machine_name} is too old to withdraw a message, so nothing was typed."
                        ),
                    ));
                }
                let is_withdrawn =
                    || self.withdrawal.as_ref().is_some_and(Withdrawal::is_withdrawn);
                let withdrawn = || {
                    ControlError::new(
                        409,
                        "withdrawn",
                        format!("The message to {} was withdrawn.", target.id),
                    )
                };

                // Helper error mapper shared across Phase 1 (VERIFY) and Phase 2 (BODY).
                let map_ack_err = |code: String, message: String| -> ControlError {
                    match code.as_str() {
                        "agent_needs_input" => blocked(),
                        "withdrawn" => withdrawn(),
                        "agent_not_running" => ControlError::new(
                            409,
                            "agent_not_running",
                            format!("Agent {} is not running", target.id),
                        ),
                        "target_changed" => ControlError::new(
                            409,
                            "target_changed",
                            format!("SSH target for {machine_name} changed; send refused."),
                        ),
                        "multiline_unsafe" => ControlError::new(
                            409,
                            "multiline_unsafe",
                            if message.is_empty() {
                                format!(
                                    "Cannot safely auto-submit a multiline batch to remote agent {}.",
                                    target.id
                                )
                            } else {
                                message
                            },
                        ),
                        _ => ControlError::new(
                            502,
                            &code,
                            if message.is_empty() {
                                format!(
                                    "Could not confirm delivery to {} on {machine_name}.",
                                    target.id
                                )
                            } else {
                                message
                            },
                        ),
                    }
                };

                // Phase 1: send ONLY target metadata (`VERIFY:<b64_meta>\n`) —
                // ZERO message body bytes — so if the alias rebound between ID
                // lookup and core-ID lookup, the replacement host fails
                // `terminal.get` / label / created_ms checks BEFORE a single
                // byte of the message body is ever transmitted!
                let meta_json = json!({
                    "expected_core_id": expected_core_id,
                    "short_addr": short_addr,
                    "target_id": target.id,
                    "expected_worktree": expected_worktree,
                    "expected_kind": expected_kind,
                    "expected_instance": expected_instance,
                    "expected_created_ms": expected_created_ms,
                    "sender_id": sender.as_ref().map(|s| s.id.as_str()),
                    "sender_label_key": labels::SENDER,
                    "force": params.now,
                    "quiet_limit": self.withdrawal.is_some().then_some(QUIET_LIMIT_SECS),
                })
                .to_string();
                let verify_line = format!("VERIFY:{}\n", base64_encode(meta_json.as_bytes()));
                if let Err(err) = stream.write_checked(verify_line.as_bytes()) {
                    stream.detach();
                    return Err(hc_error(err));
                }

                let verify_deadline = Instant::now() + Duration::from_secs(10);
                let target_verified = loop {
                    let Some(rem) = verify_deadline.checked_duration_since(Instant::now()) else {
                        let _ = stream.write_checked(b"ABORT\n");
                        break Err(ControlError::new(
                            504,
                            "send_timeout",
                            format!(
                                "Timed out verifying target agent {} on {machine_name}.",
                                target.id
                            ),
                        ));
                    };
                    match events.recv_timeout(rem) {
                        Ok(HelperEvent::Verified) => break Ok(()),
                        Ok(HelperEvent::AckErr { code, message }) => {
                            break Err(map_ack_err(code, message));
                        }
                        Ok(HelperEvent::Closed) | Err(_) => {
                            let _ = stream.write_checked(b"ABORT\n");
                            break Err(ControlError::new(
                                502,
                                "remote_send_failed",
                                format!(
                                    "Remote host {machine_name} closed before verifying target agent {}.",
                                    target.id
                                ),
                            ));
                        }
                        Ok(HelperEvent::Ready { .. }) | Ok(HelperEvent::AckOk) => {}
                    }
                };
                if let Err(err) = target_verified {
                    stream.detach();
                    return Err(err);
                }

                // Phase 2: BOTH core identity AND exact live target terminal
                // identity are proven on this bound channel — NOW release the
                // base64-encoded message body (`BODY:<b64_text>\n`).
                const MAX_REMOTE_WIRE_BYTES: usize = 4 * 1024 * 1024;
                let body_line = format!("BODY:{}\n", base64_encode(typed.as_bytes()));
                if body_line.len() > MAX_REMOTE_WIRE_BYTES {
                    let _ = stream.write_checked(b"ABORT\n");
                    stream.detach();
                    return Err(ControlError::new(
                        400,
                        "invalid_request",
                        "Message exceeds the 2 MB limit for remote host delivery.",
                    ));
                }
                for chunk in body_line.as_bytes().chunks(4096) {
                    // The helper types nothing until the line has ended, and
                    // soon gives up waiting for that.
                    if is_withdrawn() {
                        stream.detach();
                        return Err(withdrawn());
                    }
                    if let Err(err) = stream.write_checked(chunk) {
                        stream.detach();
                        return Err(hc_error(err));
                    }
                }

                let mut ack_deadline = Instant::now() + SEND_TIMEOUT;
                let mut aborted = false;
                let mut last_word = Instant::now();
                let ack = loop {
                    if !aborted && is_withdrawn() {
                        aborted = true;
                        let _ = stream.write_checked(b"ABORT\n");
                        ack_deadline = Instant::now() + WITHDRAWN_WITHIN;
                    }
                    let Some(rem) = ack_deadline.checked_duration_since(Instant::now()) else {
                        let _ = stream.write_checked(b"ABORT\n");
                        stream.detach();
                        return Err(ControlError::new(
                            504,
                            "send_timeout",
                            format!(
                                "Delivery status unknown: timed out waiting for {} to confirm the message.",
                                target.id
                            ),
                        ));
                    };
                    let wait = if self.withdrawal.is_some() && !aborted {
                        if last_word.elapsed() >= KEEP_EVERY {
                            last_word = Instant::now();
                            let _ = stream.write_checked(b"KEEP\n");
                        }
                        rem.min(WITHDRAWN_POLL)
                    } else {
                        rem
                    };
                    match events.recv_timeout(wait) {
                        // Looked at again above, or out of time there.
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Ok(HelperEvent::AckOk) => break Ok(()),
                        Ok(HelperEvent::AckErr { code, message }) => {
                            break Err(map_ack_err(code, message));
                        }
                        Ok(HelperEvent::Closed) | Err(_) => {
                            let _ = stream.write_checked(b"ABORT\n");
                            break Err(ControlError::new(
                                502,
                                "remote_send_failed",
                                format!(
                                    "Delivery status unknown: connection to {machine_name} closed before {} confirmed delivery.",
                                    target.id
                                ),
                            ));
                        }
                        Ok(HelperEvent::Ready { .. }) | Ok(HelperEvent::Verified) => {}
                    }
                };
                stream.detach();
                ack?;
                remote_labeled = true;
                if let Some(hook) = &self.after_remote_ack_hook {
                    hook();
                }
            }
        } else if params.raw || !enter {
            // Exact keystrokes: typed as they are, with no paste and no wait.
            if target.activity() == ActivityLabel::NeedsInput && !params.now {
                return Err(blocked());
            }
            let stream = self
                .hc
                .attach(
                    address,
                    target.terminal.cols.max(1),
                    target.terminal.rows.max(1),
                    0,
                    Box::new(Discard),
                )
                .map_err(hc_error)?;
            let mut bytes = typed.clone().into_bytes();
            if enter {
                bytes.push(b'\r');
            }
            stream.write(&bytes);
            // Let the bytes go out before the stream is closed behind them.
            let _ = self.hc.get(address);
            stream.detach();
        } else {
            let mut request = json!({ "terminal": address, "text": typed, "force": params.now });
            if let Some(caller) = &self.caller.hc_terminal {
                request["caller"] = Value::from(caller.clone());
            }
            match self.hc.call_within("terminal.send", request, SEND_TIMEOUT) {
                Ok(_) => {}
                Err(error) if error.kind() == Some("blocked") => return Err(blocked()),
                Err(error) => return Err(hc_error(error)),
            }
        }

        if !remote_labeled && let Some(sender) = &sender {
            let last = BTreeMap::from([(labels::SENDER.to_owned(), sender.id.clone())]);
            let _ = self.hc.label(address, &last);
        }
        if !params.raw {
            let now = iso8601(now_ms());
            let message = InboxMessage {
                id: uuid::Uuid::new_v4().to_string(),
                from_agent_id: sender.as_ref().map(|sender| sender.id.clone()),
                from_kind: sender.as_ref().map(|sender| sender.kind),
                from_worktree_name: sender.as_ref().and_then(|sender| sender.worktree_name.clone()),
                text,
                received_at: now.clone(),
                status: InboxStatus::Delivered,
                delivery_method: Delivery::Immediate,
                delivered_at: Some(now),
            };
            let worktree = target.worktree_path();
            let machine_id = verified_remote_core_id
                .or_else(|| params.expected_machine_id.clone())
                .or_else(|| machine_id_for_address(&self.hc, &target.terminal.address));
            let inbox_key = inbox::scoped_key(&inbox::InboxScope {
                agent_id: &target.id,
                worktree: &worktree,
                address: &target.terminal.address,
                machine_id: machine_id.as_deref(),
                instance: target.terminal.labels.get(labels::INSTANCE).map(String::as_str),
                created_ms: target.terminal.created_ms,
            });
            let _ = inbox::append(&self.paths, &inbox_key, &message);
        }
        Ok(SendMessageResult {
            target_id: target.id,
            delivered: Delivery::Immediate,
            queue_length: None,
            header_attached: header.is_some(),
            reason: None,
        })
    }

    /// Best-effort core-bound update of `labels::SENDER` on a remote terminal
    /// after a raw or no-Enter send, refusing to label if the alias rebound to
    /// a different core or if the target terminal identity changed.
    #[allow(clippy::too_many_arguments)]
    fn label_remote_terminal_verified(
        &self,
        machine_name: &str,
        short_addr: &str,
        expected_core_id: &str,
        target_id: &str,
        expected_worktree: Option<&str>,
        expected_kind: Option<&str>,
        expected_instance: Option<&str>,
        expected_created_ms: Option<u64>,
        sender_id: &str,
    ) {
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let Ok(helper) = self.hc.run_ephemeral(RunParams {
            argv: vec![
                "python3".to_owned(),
                "-c".to_owned(),
                REMOTE_HANDSHAKE_SEND_PYTHON.to_owned(),
                nonce.clone(),
            ],
            cwd: None,
            env: BTreeMap::new(),
            labels: BTreeMap::from([("tempest.send-helper".to_owned(), nonce.clone())]),
            cols: 200,
            rows: 24,
            on: Some(machine_name.to_owned()),
        }) else {
            return;
        };
        let (sink, events) = HelperSink::new();
        let Ok((stream, bound_helper)) =
            self.hc.attach_checked(&helper.address, 200, 24, 50, true, Box::new(sink))
        else {
            return;
        };
        if bound_helper.labels.get("tempest.send-helper").map(String::as_str)
            != Some(nonce.as_str())
        {
            stream.detach();
            return;
        }
        let ready_deadline = Instant::now() + Duration::from_secs(5);
        let ready_ok = loop {
            let Some(rem) = ready_deadline.checked_duration_since(Instant::now()) else {
                break false;
            };
            match events.recv_timeout(rem) {
                Ok(HelperEvent::Ready { core_id, nonce: got_nonce, .. }) => {
                    break got_nonce == nonce && !core_id.is_empty() && core_id == expected_core_id;
                }
                Ok(HelperEvent::AckErr { .. } | HelperEvent::Closed) | Err(_) => break false,
                Ok(HelperEvent::AckOk | HelperEvent::Verified) => {}
            }
        };
        if !ready_ok {
            let _ = stream.write_checked(b"ABORT\n");
            stream.detach();
            return;
        }
        let meta_json = json!({
            "expected_core_id": expected_core_id,
            "short_addr": short_addr,
            "target_id": target_id,
            "expected_worktree": expected_worktree,
            "expected_kind": expected_kind,
            "expected_instance": expected_instance,
            "expected_created_ms": expected_created_ms,
            "sender_id": sender_id,
            "sender_label_key": labels::SENDER,
            "label_only": true,
        })
        .to_string();
        let verify_line = format!("VERIFY:{}\n", base64_encode(meta_json.as_bytes()));
        if stream.write_checked(verify_line.as_bytes()).is_err() {
            stream.detach();
            return;
        }
        let ack_deadline = Instant::now() + Duration::from_secs(5);
        while let Some(rem) = ack_deadline.checked_duration_since(Instant::now()) {
            match events.recv_timeout(rem) {
                Ok(HelperEvent::AckOk | HelperEvent::AckErr { .. } | HelperEvent::Closed)
                | Err(_) => break,
                Ok(HelperEvent::Ready { .. } | HelperEvent::Verified) => {}
            }
        }
        stream.detach();
    }

    /// Paste text into an agent's prompt without submitting it, as the
    /// user's own paste would: bracketed, so that its newlines are part of
    /// the draft rather than Enter. The text is cleaned first. It is
    /// refused for an agent at a permission prompt, and for a program that
    /// has not asked for bracketed pastes (every agent Tempest launches
    /// does), since there the text's newlines would submit it.
    ///
    /// The paste is not recorded in the inbox: it is not sent until the
    /// user sends it, and what they send then is theirs.
    pub fn paste(&mut self, target_id: &str, message: &str) -> Result<(), ControlError> {
        let target = self.agent(target_id)?;
        if !target.terminal.is_live() {
            return Err(ControlError::new(
                409,
                "agent_not_running",
                format!("Agent {} is not running", target.id),
            ));
        }
        let text = sanitize_message(message);
        if text.trim().is_empty() {
            return Err(ControlError::bad_request("Nothing to paste"));
        }
        if target.activity() == ActivityLabel::NeedsInput {
            return Err(ControlError::new(
                409,
                "agent_needs_input",
                format!(
                    "Agent {} is waiting at a prompt, so nothing was pasted into it.",
                    target.id
                ),
            ));
        }
        let (sink, modes) = ModeSniffer::new();
        let stream = self
            .hc
            .attach(
                &target.terminal.address,
                target.terminal.cols.max(1),
                target.terminal.rows.max(1),
                0,
                Box::new(sink),
            )
            .map_err(hc_error)?;
        // The repaint that opens the stream sets the program's modes; it
        // may come in more than one piece.
        let mut bracketed = None;
        if let Ok(first) = modes.recv_timeout(Duration::from_secs(2)) {
            bracketed = first.or(bracketed);
            while let Ok(more) = modes.recv_timeout(Duration::from_millis(150)) {
                bracketed = more.or(bracketed);
            }
        }
        if bracketed != Some(true) {
            stream.detach();
            return Err(ControlError::new(
                409,
                "paste_unsupported",
                format!(
                    "Agent {} does not take bracketed pastes, so the text could not be put in its prompt without sending it.",
                    target.id
                ),
            ));
        }
        stream.write(format!("\x1b[200~{text}\x1b[201~").as_bytes());
        // Let the bytes go out before the stream is closed behind them.
        let _ = self.hc.get(&target.terminal.address);
        stream.detach();
        Ok(())
    }

    /// Answer whoever last sent the caller a message, or else whoever
    /// launched it.
    pub fn reply(
        &mut self,
        message: String,
        from: Option<String>,
        no_header: bool,
        now: bool,
    ) -> Result<SendMessageResult, ControlError> {
        self.ensure_host_agent_control_enabled()?;
        let Some(me) = from.clone().or(self.caller.agent_id.clone()) else {
            return Err(ControlError::bad_request(
                "tempest agent reply must be run from an agent tab (TEMPEST_AGENT_ID is not set); use tempest agent send <id> instead",
            ));
        };
        let me = self.agent(&me)?;
        let Some(target) = me.label(labels::SENDER).or(me.label(labels::PARENT)) else {
            return Err(ControlError::new(
                400,
                "no_reply_target",
                "No agent has messaged or launched this agent, so there is nobody to reply to; use tempest agent send <id>",
            ));
        };
        self.send(SendMessageParams {
            target_id: target.clone(),
            message,
            from_agent_id: Some(me.id),
            no_header,
            raw: false,
            now,
            enter: None,
            ..Default::default()
        })
        .map_err(|error| {
            if error.code == "agent_not_found"
                && let Some(host) = &self.caller.host
            {
                ControlError::not_found(
                    "agent_not_found",
                    format!(
                        "Reply target {target} is not running on SSH host '{}' (cross-host replies are not supported)",
                        host.machine
                    ),
                )
            } else {
                error
            }
        })
    }

    /// The messages in an agent's inbox: the caller's own unless one is named.
    pub fn messages(
        &mut self,
        target: Option<&str>,
        limit: Option<usize>,
        pending_only: bool,
    ) -> Result<AgentMessagesResult, ControlError> {
        self.ensure_host_agent_control_enabled()?;
        let Some(id) = target.map(str::to_owned).or(self.caller.agent_id.clone()) else {
            return Err(ControlError::bad_request(
                "Specify an agent id (this is not an agent tab, so there is no inbox of its own)",
            ));
        };
        let agent = self.agent(&id)?;
        let worktree = agent.worktree_path();
        let machine_id = machine_id_for_address(&self.hc, &agent.terminal.address);
        let mut messages = inbox::read_scoped(
            &self.paths,
            &inbox::InboxScope {
                agent_id: &agent.id,
                worktree: &worktree,
                address: &agent.terminal.address,
                machine_id: machine_id.as_deref(),
                instance: agent.terminal.labels.get(labels::INSTANCE).map(String::as_str),
                created_ms: agent.terminal.created_ms,
            },
        );
        if pending_only {
            messages.retain(|message| {
                matches!(message.status, InboxStatus::Queued | InboxStatus::Held)
            });
        }
        let limit = limit.unwrap_or(20).clamp(1, inbox::MAX_MESSAGES);
        let skip = messages.len().saturating_sub(limit);
        Ok(AgentMessagesResult {
            id: agent.id.clone(),
            kind: agent.kind,
            running: agent.terminal.is_live(),
            queued_message_count: 0,
            user_typing: false,
            messages: messages.split_off(skip),
        })
    }

    /// The last `lines` lines of an agent's terminal, as plain text, or
    /// with `raw` keeping the escape sequences of its colours and styles.
    pub fn read(
        &mut self,
        target: &str,
        lines: usize,
        raw: bool,
    ) -> Result<ReadOutputResult, ControlError> {
        self.ensure_host_agent_control_enabled()?;
        let agent = self.agent(target)?;
        let lines = lines.clamp(1, 10_000);
        let text = if raw {
            self.read_raw(&agent.terminal.address, lines)?
        } else {
            self.hc.read(&agent.terminal.address, lines as u32).map_err(hc_error)?
        };
        let lines = tail_lines(&text, lines);
        Ok(ReadOutputResult {
            id: agent.id,
            kind: agent.kind,
            running: agent.terminal.is_live(),
            source: "xterm".to_owned(),
            text: lines.join("\n"),
            lines,
        })
    }

    /// A terminal's screen and `lines` lines of history with their escape
    /// sequences. herdr-core's plain read drops them, so watch the
    /// terminal's stream and play its first paint (and any output that
    /// comes while it does) into a terminal of the same size, then write
    /// that out, as tempest2 serializes its xterm.
    fn read_raw(&self, address: &str, lines: usize) -> Result<String, ControlError> {
        let (sender, receiver) = mpsc::channel();
        let (attachment, terminal) = self
            .hc
            .observe(address, lines as u32, Box::new(RawSink(Some(sender))))
            .map_err(hc_error)?;
        let size = tempest_term::TermSize::new(terminal.cols, terminal.rows);
        let mut replay = tempest_term::Replay::new(size, lines);
        // The paint comes in pieces with nothing to mark its end: take what
        // comes until the stream goes quiet, or for a while at most when the
        // program never stops printing. Each piece is played as it comes,
        // so nothing piles up.
        let first = receiver.recv_timeout(RAW_READ_FIRST);
        let Ok(first) = first else {
            attachment.detach();
            return Err(ControlError::new(
                503,
                "herdr_core_unavailable",
                "herdr-core sent nothing for the terminal's screen; try again",
            ));
        };
        replay.feed(&first);
        let deadline = Instant::now() + RAW_READ_LIMIT;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match receiver.recv_timeout(RAW_READ_QUIET.min(left)) {
                Ok(piece) => replay.feed(&piece),
                Err(_) => break,
            }
        }
        attachment.detach();
        Ok(replay.finish(lines + usize::from(size.rows)))
    }

    // --- Waiting ---

    fn wait_result(agent: &Agent, status: WaitStatus) -> WaitResult {
        let capabilities = agent.capabilities();
        WaitResult {
            id: agent.id.clone(),
            kind: agent.kind,
            status,
            exit_code: status.exit_code(),
            activity_state: agent.activity(),
            limitations: capabilities.limitations.clone(),
            activity_capabilities: capabilities,
            process_exit_code: None,
            message: None,
            reason: None,
        }
    }

    /// Wait until an agent finishes its turn, needs input, exits, or
    /// sends the caller a message, whichever `wait_for` asks for.
    /// `timeout` of `None` waits for ever.
    pub fn wait(
        &mut self,
        target: &str,
        wait_for: WaitTarget,
        timeout: Option<Duration>,
    ) -> Result<WaitResult, ControlError> {
        self.ensure_host_agent_control_enabled()?;
        let mut agent = self.agent(target)?;
        if self.caller.agent_id.as_deref() == Some(agent.id.as_str()) {
            return Err(ControlError::new(
                400,
                "invalid_request",
                "An agent cannot wait on itself",
            ));
        }
        let capabilities = agent.capabilities();
        let unsupported = match wait_for {
            WaitTarget::Any | WaitTarget::Idle => !capabilities.idle,
            WaitTarget::NeedsInput => !capabilities.needs_input,
            WaitTarget::Exit | WaitTarget::Message => false,
        };
        if unsupported && agent.terminal.is_live() {
            let reason = capabilities
                .reason
                .clone()
                .or_else(|| capabilities.limitations.as_ref().and_then(|all| all.first().cloned()));
            return Ok(WaitResult { reason, ..Self::wait_result(&agent, WaitStatus::Unsupported) });
        }

        let deadline = timeout.and_then(|timeout| Instant::now().checked_add(timeout));
        // Messages the agent sends the caller from here on end the wait.
        let me = self.caller.agent_id.clone();
        let started = iso8601(now_ms());
        loop {
            agent = self.agent(&agent.id)?;
            if let Some(me) = &me
                && wait_for != WaitTarget::Exit
            {
                let mine = match self.find_agent(me).ok().flatten() {
                    Some(self_agent) => {
                        let worktree = self_agent.worktree_path();
                        let machine_id =
                            machine_id_for_address(&self.hc, &self_agent.terminal.address);
                        inbox::read_scoped(
                            &self.paths,
                            &inbox::InboxScope {
                                agent_id: &self_agent.id,
                                worktree: &worktree,
                                address: &self_agent.terminal.address,
                                machine_id: machine_id.as_deref(),
                                instance: self_agent
                                    .terminal
                                    .labels
                                    .get(labels::INSTANCE)
                                    .map(String::as_str),
                                created_ms: self_agent.terminal.created_ms,
                            },
                        )
                    }
                    // Unresolved callers never read the ambiguous legacy
                    // unscoped inbox file so mixed-version/remote records can
                    // never be attributed to them.
                    None => Vec::new(),
                };
                let from_target = mine
                    .iter()
                    .filter(|message| message.received_at >= started)
                    .find(|message| message.from_agent_id.as_deref() == Some(agent.id.as_str()));
                if let Some(message) = from_target {
                    let incoming = IncomingMessage {
                        from_agent_id: agent.id.clone(),
                        from_kind: agent.kind,
                        from_worktree_name: message.from_worktree_name.clone(),
                        text: message.text.clone(),
                        received_at: message.received_at.clone(),
                    };
                    return Ok(WaitResult {
                        message: Some(incoming),
                        ..Self::wait_result(&agent, WaitStatus::Message)
                    });
                }
            }
            if !agent.terminal.is_live() {
                let mut result = Self::wait_result(&agent, WaitStatus::Exited);
                result.process_exit_code = agent.terminal.exit_code;
                if wait_for == WaitTarget::Exit {
                    result.exit_code = ExitCode::Idle;
                }
                return Ok(result);
            }
            let activity = agent.activity();
            let wanted = match (wait_for, activity) {
                (WaitTarget::Any | WaitTarget::NeedsInput, ActivityLabel::NeedsInput) => {
                    Some(WaitStatus::NeedsInput)
                }
                (WaitTarget::Any | WaitTarget::Idle, ActivityLabel::Idle) => Some(WaitStatus::Idle),
                _ => None,
            };
            if let Some(status) = wanted {
                return Ok(Self::wait_result(&agent, status));
            }

            let left = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
            if left.is_some_and(|left| left.is_zero()) {
                return Ok(Self::wait_result(&agent, WaitStatus::Timeout));
            }
            // herdr-core can wait for a working program to stop. Anything
            // else it would answer at once, so look again after a pause.
            if activity == ActivityLabel::Working {
                let slice = left.map_or(self.wait_slice, |left| left.min(self.wait_slice));
                let mut request = json!({
                    "terminal": agent.terminal.address,
                    "timeout": slice.as_secs_f64().max(0.1),
                });
                if let Some(caller) = &self.caller.hc_terminal {
                    request["caller"] = Value::from(caller.clone());
                }
                let _ =
                    self.hc.call_within("terminal.wait", request, slice + Duration::from_secs(10));
            } else {
                std::thread::sleep(left.map_or(self.poll, |left| left.min(self.poll)));
            }
        }
    }

    // --- Background sessions ---

    /// Every live terminal Tempest has running in herdr-core, agents and shells.
    pub fn sessions(&self) -> Result<Vec<HcTerminal>, ControlError> {
        let ours = BTreeMap::from([(labels::OWNER.to_owned(), "1".to_owned())]);
        Ok(self
            .hc
            .list(&ours)
            .map_err(hc_error)?
            .into_iter()
            .filter(|terminal| self.visible_in_this_core(terminal))
            .collect())
    }

    /// Every terminal Tempest owns in herdr-core, INCLUDING finished terminals
    /// (used for post-launch run-ID reconciliation when an agent exits before a
    /// timed-out launch reply is reconciled).
    pub fn all_sessions(&self) -> Result<Vec<HcTerminal>, ControlError> {
        let ours = BTreeMap::from([(labels::OWNER.to_owned(), "1".to_owned())]);
        Ok(self
            .hc
            .list_all(&ours)
            .map_err(hc_error)?
            .into_iter()
            .filter(|terminal| self.visible_in_this_core(terminal))
            .collect())
    }

    /// Stop one terminal, by its exact herdr-core address or its Tempest id.
    /// Exact core addresses always win over label collisions; label lookups use
    /// the same local-over-remote priority as `find_agent` and refuse ambiguous
    /// multi-host remote duplicates.
    pub fn stop_session(&self, id: &str) -> Result<bool, ControlError> {
        let sessions = self.sessions()?;
        if let Some(exact) = sessions.iter().find(|terminal| terminal.address == id) {
            return self.hc.kill(&exact.address).map(|()| true).map_err(hc_error);
        }
        let mut by_label: Vec<HcTerminal> = sessions
            .into_iter()
            .filter(|terminal| terminal.labels.get(labels::TERMINAL).is_some_and(|own| own == id))
            .collect();
        if by_label.is_empty() {
            return Ok(false);
        }
        if by_label.len() > 1 {
            let live_local_exists =
                by_label.iter().any(|t| t.is_live() && !t.address.contains('/'));
            if !live_local_exists {
                let live_remote_machines: std::collections::BTreeSet<&str> = by_label
                    .iter()
                    .filter(|t| t.is_live() && t.address.contains('/'))
                    .filter_map(|t| t.address.split('/').next())
                    .collect();
                if live_remote_machines.len() > 1 {
                    return Err(ControlError::new(
                        409,
                        "ambiguous_agent_id",
                        format!(
                            "Multiple live remote sessions share id {id:?} across hosts ({}); pass the exact core address (machine/tN) instead.",
                            live_remote_machines.into_iter().collect::<Vec<_>>().join(", ")
                        ),
                    ));
                }
            }
            by_label.sort_by_key(Self::agent_priority);
        }
        self.hc.kill(&by_label[0].address).map(|()| true).map_err(hc_error)
    }

    /// Stop every terminal of Tempest's but the caller's own, which would
    /// otherwise be stopped part way through. Returns how many were stopped
    /// and how many could not be.
    pub fn stop_all_sessions(&self) -> Result<(usize, usize), ControlError> {
        let caller = self.caller.hc_terminal.as_deref();
        let sessions: Vec<_> = self
            .sessions()?
            .into_iter()
            .filter(|terminal| Some(terminal.address.as_str()) != caller)
            .collect();
        let stopped =
            sessions.iter().filter(|terminal| self.hc.kill(&terminal.address).is_ok()).count();
        Ok((stopped, sessions.len() - stopped))
    }
}

/// A run as callers are told of it: without the clones on hosts, as the path of one
/// can hold a sign-in, and without secrets in contestant error fields.
fn to_show(mut run: FanOutRun) -> FanOutRun {
    for contestant in &mut run.contestants {
        contestant.host_repo = None;
    }
    run.redact_secrets();
    run
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use tempest_hc::{Foreground, HcError, HcTerminal, Status, labels};

    use super::{
        Caller, REMOTE_HANDSHAKE_SEND_PYTHON, base64_encode, bracketed_paste_setting, busy_doing,
        cut_short, env_secret_values, hc_error, run_error,
    };

    /// A stand-in for `hc connect` on a host. It logs what is asked of it, and
    /// answers a message only once there is a file `typed` beside it.
    const HOST_HC: &str = r#"#!/usr/bin/env python3
import json, os, sys, time
here = os.path.dirname(os.path.abspath(__file__))
for line in sys.stdin:
    asked = json.loads(line)
    with open(here + "/log", "a") as log:
        log.write(asked["method"] + "\n")
    if asked["method"] == "terminal.send":
        while not os.path.exists(here + "/typed"):
            time.sleep(0.02)
    result = {
        "hello": {"core": {"id": "core"}, "version": os.environ["HOST_VERSION"]},
        "terminal.get": {
            "address": "t1", "state": "live", "created_ms": 1,
            "labels": {"tempest": "1", "tempest.terminal": "a1"},
        },
    }.get(asked["method"], {})
    print(json.dumps({"id": asked["id"], "result": result}), flush=True)
"#;

    /// Has the helper take a second and a half to put a message in a file, once
    /// there is a file `slow` beside this one.
    const SLOW_DISK: &str = r#"
import os, time
fsync = os.fsync
def slow(fd):
    if os.path.exists(os.path.dirname(os.path.abspath(__file__)) + "/slow"):
        time.sleep(1.5)
    fsync(fd)
os.fsync = slow
"#;

    /// The helper that types a message on a host, run here.
    struct Helper {
        dir: tempfile::TempDir,
        child: std::process::Child,
        said: std::io::BufReader<std::process::ChildStdout>,
    }

    impl Helper {
        /// One on a host whose herdr-core says it is of `version`, and what it
        /// says first.
        fn on(version: &str) -> (Helper, String) {
            use std::os::unix::fs::PermissionsExt as _;

            let dir = tempfile::tempdir().unwrap();
            let hc = dir.path().join("hc");
            std::fs::write(&hc, HOST_HC).unwrap();
            std::fs::set_permissions(&hc, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::write(dir.path().join("sitecustomize.py"), SLOW_DISK).unwrap();
            let path = std::env::var("PATH").unwrap_or_default();
            let mut child = std::process::Command::new("python3")
                .args(["-c", REMOTE_HANDSHAKE_SEND_PYTHON, "nonce"])
                .env("PATH", format!("{}:{path}", dir.path().display()))
                .env("PYTHONPATH", dir.path())
                .env("HOME", dir.path())
                .env("HOST_VERSION", version)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let said = std::io::BufReader::new(child.stdout.take().unwrap());
            let mut helper = Helper { dir, child, said };
            let ready = helper.says();
            (helper, ready)
        }

        /// One that has been told whom the message is for.
        fn start(quiet_limit: Option<f32>) -> Helper {
            let (mut helper, ready) = Helper::on("0.1.22");
            assert_eq!(ready, "READY:core:nonce:0.1.22;");
            let meta = serde_json::json!({
                "expected_core_id": "core", "short_addr": "t1", "target_id": "a1",
                "quiet_limit": quiet_limit,
            });
            helper.tell(&format!("VERIFY:{}\n", base64_encode(meta.to_string().as_bytes())));
            assert_eq!(helper.says(), "VERIFIED:;");
            helper
        }

        fn tell(&mut self, what: &str) {
            use std::io::Write as _;
            self.child.stdin.as_mut().unwrap().write_all(what.as_bytes()).unwrap();
        }

        fn says(&mut self) -> String {
            use std::io::BufRead as _;
            let mut line = String::new();
            self.said.read_line(&mut line).unwrap();
            line.trim_end().to_owned()
        }

        /// Whether the message has been handed to the host's herdr-core.
        fn has_sent(&self) -> bool {
            let log = std::fs::read_to_string(self.dir.path().join("log")).unwrap();
            log.lines().any(|method| method == "terminal.send")
        }

        fn wait_until_sent(&self) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !self.has_sent() {
                assert!(std::time::Instant::now() < deadline, "the message was never sent");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }

    impl Drop for Helper {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn body(text: &str) -> String {
        format!("BODY:{}\n", base64_encode(text.as_bytes()))
    }

    #[test]
    fn a_message_withdrawn_as_it_arrives_on_a_host_is_not_sent_there() {
        let mut helper = Helper::start(Some(10.0));
        helper.tell(&format!("{}ABORT\n", body("one\ntwo")));
        assert_eq!(helper.says(), "ACK:ERR:withdrawn:;");
        assert!(!helper.has_sent());
        // Nor is the file it was put in left there.
        let messages = helper.dir.path().join(".local/share/tempest/messages");
        assert_eq!(std::fs::read_dir(messages).unwrap().count(), 0);
    }

    #[test]
    fn a_message_that_waits_on_a_host_is_withdrawn_when_told_to() {
        let mut helper = Helper::start(Some(10.0));
        helper.tell(&body("hello"));
        helper.wait_until_sent();
        for part in ["KEEP\n", "KEEP\nAB", "ORT\n"] {
            helper.tell(part);
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(helper.says(), "ACK:ERR:withdrawn:;");
    }

    #[test]
    fn a_message_that_waits_on_a_host_is_withdrawn_when_nothing_is_heard() {
        let mut helper = Helper::start(Some(0.35));
        helper.tell(&body("hello"));
        // It waits on for as long as it is told that it is wanted.
        let started = std::time::Instant::now();
        for _ in 0..4 {
            std::thread::sleep(std::time::Duration::from_millis(120));
            helper.tell("KEEP\n");
        }
        assert_eq!(helper.says(), "ACK:ERR:withdrawn:;");
        assert!(started.elapsed() > std::time::Duration::from_millis(750));
    }

    #[test]
    fn silence_counts_while_a_message_is_put_in_a_file_on_a_host() {
        let mut helper = Helper::start(Some(0.35));
        std::fs::write(helper.dir.path().join("slow"), "").unwrap();
        helper.tell(&body("one\ntwo"));
        assert_eq!(helper.says(), "ACK:ERR:withdrawn:;");
        assert!(!helper.has_sent());
    }

    #[test]
    fn a_host_that_does_not_clearly_say_its_version_says_none() {
        assert_eq!(Helper::on("0.2.0-beta.1").1, "READY:core:nonce:0.2.0-beta.1;");
        for unclear in ["0.1.19 2", "0.1.19;2", "0.1.1:92", "0.1.192\n", ""] {
            assert_eq!(Helper::on(unclear).1, "READY:core:nonce:;", "{unclear:?}");
        }
    }

    #[test]
    fn a_message_that_cannot_be_withdrawn_waits_without_a_word() {
        let mut helper = Helper::start(None);
        helper.tell(&body("hello"));
        helper.wait_until_sent();
        std::thread::sleep(std::time::Duration::from_millis(500));
        std::fs::write(helper.dir.path().join("typed"), "").unwrap();
        assert_eq!(helper.says(), "ACK:OK;");
    }

    #[test]
    fn an_agent_that_may_have_started_is_told_of_with_its_id() {
        let refused = |kind: &str, message: &str| HcError::Refused {
            kind: kind.into(),
            message: message.into(),
        };
        let error = run_error(HcError::Disconnected, "a1", None, &[]);
        assert!(error.agent_may_be_running);
        assert_eq!(
            error.message,
            "the connection to herdr-core was lost. The agent may be running all the same: \
             before starting another, look for a1 in the list of all agents."
        );
        assert_eq!(error.to_json()["agentMayBeRunning"], true);

        // The list does not have every agent, so that it is not there may say nothing.
        let lost = refused("unavailable", "lost the line to box during the call");
        let error = run_error(lost, "a1", Some("box"), &[]);
        assert!(error.agent_may_be_running);
        assert!(error.message.ends_with("It is listed only while box is connected."), "{error}");
        let error = run_error(refused("unreadable", "no address."), "a1", None, &[]);
        assert!(error.agent_may_be_running && error.message.starts_with("no address. The agent"));
        assert!(error.message.contains("It can be missing there"), "{error}");

        // Multiple trailing periods (e.g. a bare password ending in `..`) stay
        // intact so sibling secret redaction still matches the collected value.
        let (_, prepare_secrets) =
            tempest_core::redact::without_secrets_in_output_collecting("PASSWORD='orchid-742..'");
        let dotted = run_error(refused("unreadable", "rejected orchid-742.."), "a1", None, &[]);
        assert!(
            dotted.message.starts_with("rejected orchid-742.. The agent"),
            "{}",
            dotted.message
        );
        let redacted = tempest_core::redact::without_secrets_in_output_with_extra(
            &dotted.message,
            &prepare_secrets,
        );
        assert!(redacted.starts_with("rejected … The agent"), "{redacted}");
        assert!(!redacted.contains("orchid-742"), "{redacted}");

        // `run_error` also retains collected secrets from the raw refusal so
        // fan-out can redact bare copies in sibling contestants even though
        // `error.message` is already masked.
        let mut labeled = run_error(
            refused("spawn_failed", "NPM_TOKEN=sample-value-12345"),
            "a1",
            Some("box"),
            &[],
        );
        assert_eq!(labeled.message, "NPM_TOKEN=…");
        assert_eq!(
            tempest_core::redact::without_secrets_in_output_with_extra(
                "authentication rejected sample-value-12345",
                &labeled.take_collected_secrets(),
            ),
            "authentication rejected …"
        );

        // An uncertain SSH launch also masks secrets collected from the reason
        // if they appear in the machine-name suffix (and vice versa).
        let ssh_echo =
            run_error(refused("unavailable", "PASSWORD=orchid-742"), "a1", Some("orchid-742"), &[]);
        assert!(ssh_echo.agent_may_be_running);
        assert!(!ssh_echo.message.contains("orchid-742"), "{}", ssh_echo.message);
        assert!(
            ssh_echo.message.ends_with("It is listed only while … is connected."),
            "{}",
            ssh_echo.message
        );

        let unended = refused("unavailable", "lost the line to box during the call\u{1b}]0;box");
        let error = run_error(unended, "a1", Some("box"), &[]);
        let shown = tempest_core::browser::snapshot::strip_terminal_escapes(&error.message);
        assert!(shown.contains("during the call. The agent may") && shown.contains("for a1 in"));
        // One that is ended, in any of the ways there are, takes nothing with it.
        for title in ["\u{1b}]0;box\u{9c}", "\u{1b}]0;box\u{7}", "\u{9d}0;box\u{9c}"] {
            let error =
                run_error(refused("unavailable", &format!("{title}reset")), "a1", None, &[]);
            assert!(error.message.starts_with("reset. The agent may"), "{error}");
        }

        let error = run_error(refused("spawn_failed", "no such program"), "a1", Some("box"), &[]);
        assert_eq!(error.message, "no such program");
        assert!(!error.agent_may_be_running && !error.to_json().contains_key("agentMayBeRunning"));
    }

    #[test]
    fn failed_agent_launch_errors_hide_secrets_and_escape_sequences() {
        let refused = |kind: &str, message: &str| HcError::Refused {
            kind: kind.into(),
            message: message.into(),
        };

        // Launch that may have gone through (`may_be_done() == true`).
        let may_have = run_error(
            refused(
                "unavailable",
                "lost the line to box during the call: https://build:demo-pass@forge.test/app.git?token=q-secret#frag",
            ),
            "a1",
            Some("box"),
            &[],
        );
        assert!(may_have.agent_may_be_running);
        assert!(!may_have.message.contains("demo-pass"), "{}", may_have.message);
        assert!(!may_have.message.contains("q-secret"), "{}", may_have.message);
        assert!(
            may_have.message.contains("https://…@forge.test/app.git?…"),
            "{}",
            may_have.message
        );
        assert!(
            may_have.message.contains("look for a1 in the list of all agents."),
            "{}",
            may_have.message
        );

        // Escape sequence inside scheme + bare carriage return inside sign-in.
        let split = run_error(
            refused(
                "unavailable",
                "lost the line to box during the call: https:\x1b[0m//build:cr-pass\r@forge.test/app.git",
            ),
            "a1",
            Some("box"),
            &[],
        );
        assert!(split.agent_may_be_running);
        assert!(!split.message.contains("cr-pass"), "{}", split.message);
        assert!(split.message.contains("https://…@forge.test/app.git"), "{}", split.message);

        // Launch that was refused (`may_be_done() == false`).
        for error in [
            run_error(
                refused(
                    "spawn_failed",
                    "failed in https://build:demo-pass@forge.test/app.git (Authorization: Bearer top-secret-token)",
                ),
                "a1",
                Some("box"),
                &[],
            ),
            run_error(
                refused(
                    "spawn_failed",
                    r#"failed in https:\/\/build:demo-pass@forge.test/app.git"#,
                ),
                "a1",
                Some("box"),
                &[],
            ),
            run_error(
                refused(
                    "spawn_failed",
                    "failed in https:\x1b[0m//build:demo-pass\r@forge.test/app.git\x1b]0;box",
                ),
                "a1",
                None,
                &[],
            ),
            run_error(
                refused(
                    "spawn_failed",
                    "clone failed: https://build:demo-pass\n@forge.test/app.git",
                ),
                "a1",
                None,
                &[],
            ),
            run_error(
                HcError::Unavailable(
                    "socket error for https://build:demo-pass@forge.test/app.git".into(),
                ),
                "a1",
                None,
                &[],
            ),
        ] {
            assert!(!error.agent_may_be_running);
            assert!(!error.message.contains("demo-pass"), "{}", error.message);
            assert!(!error.message.contains("top-secret-token"), "{}", error.message);
            assert!(!error.message.contains('\x1b'), "{:?}", error.message);
            assert!(error.message.contains("https://…@forge.test/app.git"), "{}", error.message);
        }

        // Bare carriage return splitting the URL scheme (`https:\r//...`) is redacted too.
        let cr_scheme = run_error(
            refused("spawn_failed", "clone failed: https:\r//build:demo-pass@forge.test/app.git"),
            "a1",
            None,
            &[],
        );
        assert!(!cr_scheme.agent_may_be_running);
        assert!(!cr_scheme.message.contains("demo-pass"), "{}", cr_scheme.message);
        assert!(cr_scheme.message.contains("…@forge.test/app.git"), "{}", cr_scheme.message);

        // Configured Keychain secret values forwarded to the launch are hidden even
        // when a diagnostic quotes the bare value alone.
        let mut env = BTreeMap::new();
        env.insert(tempest_core::agents::GIVEN_ENV_NAMES.to_owned(), "BUILD_TOKEN,FLAG".to_owned());
        env.insert("BUILD_TOKEN".to_owned(), "orchid-417".to_owned());
        env.insert("FLAG".to_owned(), "1".to_owned());
        let known = env_secret_values(&env);
        for error in [
            run_error(
                refused("spawn_failed", "invalid credential 'orchid-417'"),
                "a1",
                None,
                &known,
            ),
            run_error(
                refused(
                    "unavailable",
                    "lost line during the call: invalid credential 'orc\x1b[0mhid-417'",
                ),
                "a1",
                Some("box"),
                &known,
            ),
            run_error(
                refused("spawn_failed", r#"invalid credential "orchid\u002d417""#),
                "a1",
                None,
                &known,
            ),
        ] {
            assert!(!error.message.contains("orchid-417"), "{}", error.message);
            assert!(error.message.contains("invalid credential"), "{}", error.message);
        }

        // Token-shaped SSH host names are also cleaned in uncertain-launch guidance.
        let token_host = run_error(
            refused("unavailable", "lost the line to ptk_example12345 during the call"),
            "a1",
            Some("ptk_example12345"),
            &[],
        );
        assert!(token_host.agent_may_be_running);
        assert!(!token_host.message.contains("ptk_example12345"), "{}", token_host.message);
        assert!(
            token_host.message.ends_with("It is listed only while … is connected."),
            "{}",
            token_host.message
        );

        // `hc_error` (also returned during host launch setup) redacts too.
        for error in [
            hc_error(refused(
                "unavailable",
                "box is unreachable: https://build:demo-pass@forge.test/app.git",
            )),
            hc_error(HcError::Unavailable(
                "connect https:\x1b[0m//build:demo-pass@forge.test/app.git".into(),
            )),
        ] {
            assert!(!error.message.contains("demo-pass"), "{}", error.message);
            assert!(!error.message.contains('\x1b'), "{:?}", error.message);
            assert!(error.message.contains("https://…@forge.test/app.git"), "{}", error.message);
        }

        // Structured error codes from `herdr-core` must not leak tokens or malformed text.
        for safe_kind in
            ["unavailable", "not_found", "machine_unknown", "blocked", "no_git_for_windows"]
        {
            assert_eq!(hc_error(refused(safe_kind, "failed")).code, safe_kind);
        }
        for unsafe_kind in [
            "ptk_example12345",
            "ghp_1234567890abcdef1234567890abcdef1234",
            "https://build:demo-pass@forge.test/app.git",
            "bad\x1b[31mcode",
            "bad code",
            "",
        ] {
            let err = hc_error(refused(unsafe_kind, &format!("rejected {unsafe_kind}")));
            assert_eq!(err.code, "herdr_core_error", "kind={unsafe_kind:?}");
            let json = serde_json::Value::Object(err.to_json()).to_string();
            assert!(!json.contains("ptk_example12345"), "{json}");
            assert!(!json.contains("demo-pass"), "{json}");
        }
        // Underscore-embedded provider tokens in a refusal code are rejected too.
        let embedded = hc_error(refused("failed_ptk_example12345", "launch refused"));
        assert_eq!(embedded.code, "herdr_core_error");
        let embedded_json = serde_json::Value::Object(embedded.to_json()).to_string();
        assert!(!embedded_json.contains("ptk_example12345"), "{embedded_json}");
        // A refusal code matching a secret removed from its own message is replaced too.
        for message in [
            "PASSWORD=orchid-417",
            "https://build:orchid-417@forge.test/app.git",
            r#"{"password":"orchid\u002d417"}"#,
        ] {
            let err = hc_error(refused("orchid-417", message));
            assert_eq!(err.code, "herdr_core_error", "message={message:?}");
            let json = serde_json::Value::Object(err.to_json()).to_string();
            assert!(!json.contains("orchid-417"), "{json}");
        }
        // A normal error code stays intact even if the message ends with a header prefix
        // or an unterminated PEM private-key block.
        assert_eq!(hc_error(refused("unavailable", "Authorization: Bearer")).code, "unavailable");
        assert_eq!(
            hc_error(refused(
                "unavailable",
                "Could not load key:\n-----BEGIN PRIVATE KEY-----\nQUJD",
            ))
            .code,
            "unavailable"
        );
    }

    #[test]
    fn an_unended_escape_sequence_does_not_hide_which_agents_may_be_running() {
        let unsure = ["cut-claude\u{1b}P: look for a1".to_owned(), "cut-codex: look for a2".into()];
        for start in ["\u{1b}]", "\u{1b}P", "\u{1b}[", "\u{9d}", "\u{1b}"] {
            let error = cut_short(400, "failed", format!("no folder /r/{start}"), &unsure);
            let shown = tempest_core::browser::snapshot::strip_terminal_escapes(&error.message);
            assert!(shown.starts_with("no folder /r/\ncut-claude"), "{start:?}: {shown:?}");
            assert!(shown.ends_with("\ncut-codex: look for a2"), "{start:?}: {shown:?}");
            assert!(error.agent_may_be_running);
        }
        let error = cut_short(400, "failed", "no\nfolder".into(), &[]);
        assert!(error.message == "no\nfolder" && !error.agent_may_be_running);
    }

    #[test]
    fn a_terminal_is_busy_when_ending_it_would_interrupt_something() {
        let terminal = |kind: &str, state: Option<&str>, program: Option<&str>| HcTerminal {
            state: "live".into(),
            labels: BTreeMap::from([
                (labels::TERMINAL.to_owned(), "t".to_owned()),
                (labels::KIND.to_owned(), kind.to_owned()),
            ]),
            status: state.map(|state| Status { state: state.into(), ..Default::default() }),
            foreground: program.map(|name| Foreground { name: name.into(), ..Default::default() }),
            ..Default::default()
        };
        let doing = |kind, state, program| busy_doing(&terminal(kind, state, program));

        assert_eq!(doing("claude", Some("working"), None).as_deref(), Some("working"));
        assert!(doing("codex", Some("blocked"), None).unwrap().contains("answer"));
        // An agent that reports nothing may be in the middle of anything.
        assert!(doing("pi", None, None).is_some());
        // Its own program in the foreground is not what makes one busy.
        assert_eq!(doing("claude", Some("idle"), Some("claude")), None);
        assert_eq!(doing("claude", Some("done"), Some("claude")), None);

        assert_eq!(doing("shell", None, Some("cargo")).as_deref(), Some("running cargo"));
        assert_eq!(doing("shell", None, Some("-zsh")), None);
        assert_eq!(doing("shell", None, None), None);
        // A script goes by its shell's name.
        let mut script = terminal("shell", None, Some("bash"));
        script.foreground.as_mut().unwrap().argv = vec!["/bin/bash".into(), "build.sh".into()];
        assert_eq!(busy_doing(&script).as_deref(), Some("running bash"));

        let finished = HcTerminal { state: "finished".into(), ..terminal("pi", None, None) };
        assert_eq!(busy_doing(&finished), None);
    }

    #[test]
    fn the_caller_worktree_comes_from_either_name_of_the_variable() {
        let caller = |vars: &[(&str, &str)]| {
            let vars: Vec<(String, String)> =
                vars.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect();
            let env = move |name: &str| {
                vars.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone())
            };
            Caller::from_env(&env, "/cwd".into()).worktree_path
        };
        assert_eq!(caller(&[("TEMPEST_WORKTREE_PATH", "/new")]).as_deref(), Some("/new"));
        assert_eq!(caller(&[("TEMPEST_WORKSPACE_PATH", "/old")]).as_deref(), Some("/old"));
        // An older build set only the old name; the new one was inherited.
        let both = [("TEMPEST_WORKSPACE_PATH", "/mine"), ("TEMPEST_WORKTREE_PATH", "/inherited")];
        assert_eq!(caller(&both).as_deref(), Some("/mine"));
        assert_eq!(caller(&[]), None);
    }

    #[test]
    fn bracketed_paste_is_read_from_the_last_mode_change_naming_it() {
        assert_eq!(bracketed_paste_setting(b"plain text"), None);
        assert_eq!(bracketed_paste_setting(b"\x1b[?2004h"), Some(true));
        assert_eq!(bracketed_paste_setting(b"\x1b[?2004h then \x1b[?2004l"), Some(false));
        // Among other modes, as a repaint may set them all at once.
        assert_eq!(bracketed_paste_setting(b"\x1b[?1049;2004;25h\x1b[?25l"), Some(true));
        assert_eq!(bracketed_paste_setting(b"\x1b[?20041h\x1b[?12004h"), None);
        assert_eq!(bracketed_paste_setting(b"\x1b[?2004"), None);
    }

    #[test]
    fn cut_short_message_hides_sign_ins_even_across_escape_sequences() {
        let shown = super::cut_short_message(
            "git worktree add failed: https:\x1b[0m//build:s3cret@forge.test/repo".into(),
            &[
                "https://other:p4ss@forge.test/wt".into(),
                "fatal: https://build:cr-pass\r@forge.test/repo".into(),
                "fatal: https:\x1b[0m//build:both-pass\r@forge.test/repo".into(),
            ],
        );
        for leaked in ["s3cret", "p4ss", "cr-pass", "both-pass"] {
            assert!(!shown.contains(leaked), "leaked {leaked:?} in: {shown}");
        }
        assert!(shown.contains("https://…@forge.test/repo"), "{shown}");
        assert!(shown.contains("https://…@forge.test/wt"), "{shown}");
    }
}
