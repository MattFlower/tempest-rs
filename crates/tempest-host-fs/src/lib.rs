//! Remote filesystem and Git operations over herdr-core (`hc`) for folders
//! on SSH hosts.
//!
//! File reads and saves use herdr-core's `file.read` (paged up to 8 MiB raw)
//! and `file.write` (atomic swap, preserves permissions, follows symlinks),
//! guarded by a host-side POSIX `cksum` + writability check so same-second or
//! same-size concurrent edits and deletions are never silently overwritten.
//! Directory listing, creation, deletion, stats, and Git commands use
//! `machine.exec` with `argv` (no shell interpolation of paths or arguments),
//! verifying root containment on the host before creating or deleting entries.
//!
//! Everything here blocks on herdr-core; always call it off the main thread.

pub mod checked_diff;

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use tempest_core::companion::store::{base64_decode, base64_encode};
use tempest_core::diff_comments::{
    ContainedFileBytes, ContainedFileRead, group_bits_affect_access, is_protected_vcs_component,
};
use tempest_core::file_tree::{self, DirEntry, FsError};
use tempest_core::files::MAX_FILES;
use tempest_core::find_in_files::{self, SearchResult};
use tempest_core::hosts::{
    self, CONTAINED_CHMOD_PYTHON, CONTAINED_DELETE_SCRIPT, CONTAINED_READ_PYTHON,
    CONTAINED_READ_WITH_MODE_PYTHON, CREATE_DIR_SCRIPT, CREATE_EXCLUSIVE_PYTHON,
    CREATE_FILE_SCRIPT, GIT_TOPLEVEL_SCRIPT, LIST_DIR_SCRIPT, LIST_FILES_SCRIPT,
    PRE_SAVE_CHECK_SCRIPT, STAT_SCRIPT,
};
use tempest_core::scripts::{self, BuildFiles};
use tempest_core::vcs::git_changes::{
    ChangeType, GitChanges, GitHost, HunkActionRequest, HunkActionResult, RestorePatchSpec,
    parse_status_z_bytes,
};
use tempest_core::vcs::git_patch::{
    DiscardBackupOptions, HunkAction, HunkActionError, MAX_PATCH_BYTES, RestoreDiscardError,
    RestoreTarget, UntrackedPatchOptions, build_patch, build_untracked_file_patch_with_unix_mode,
    compute_discard_backup_digest, parse_file_patch_bytes, prune_discard_backups,
    save_discard_backup_with_options, validate_relative_path,
};
use tempest_core::vcs::{self, VcsError};
use tempest_hc::{AttachSink, HcClient, HcError, RunParams};

/// Raw byte cap shared by remote reads and `file.write` (8 MiB).
pub const MAX_REMOTE_BYTES: usize = 8 * 1024 * 1024;

/// The path on each host where this Mac's ssh-agent is forwarded to, for
/// the hosts where the user has turned that on (Settings → SSH Hosts). Kept
/// by `AppCore` (`app_view/agent_forwards.rs`); read wherever git or a
/// terminal is started there.
static AGENT_SOCKETS: std::sync::LazyLock<Mutex<std::collections::HashMap<String, String>>> =
    std::sync::LazyLock::new(Default::default);

/// Record (or, with `None`, forget) where `machine` reaches this Mac's agent.
pub fn set_agent_socket(machine: &str, socket: Option<String>) {
    let mut sockets = AGENT_SOCKETS.lock();
    match socket {
        Some(socket) => sockets.insert(machine.to_owned(), socket),
        None => sockets.remove(machine),
    };
}

/// The machines a socket is recorded for.
pub fn agent_socket_machines() -> Vec<String> {
    AGENT_SOCKETS.lock().keys().cloned().collect()
}

/// Where `machine` reaches this Mac's ssh-agent, when it is forwarded there.
pub fn agent_socket(machine: &str) -> Option<String> {
    AGENT_SOCKETS.lock().get(machine).cloned()
}

/// The environment for a program on `machine` that may talk to a git
/// server: `SSH_AUTH_SOCK` when this Mac's agent is forwarded there.
pub fn agent_env(machine: &str) -> BTreeMap<String, String> {
    agent_socket(machine)
        .map(|socket| {
            BTreeMap::from([(tempest_core::port_forward::agent::SSH_AUTH_SOCK.to_owned(), socket)])
        })
        .unwrap_or_default()
}

/// Timeout for quick filesystem operations (stat, list, mkdir, touch, rm).
const FS_TIMEOUT: Duration = Duration::from_secs(20);
/// Timeout for Find in Files on a host.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(30);
/// Timeout for Git commands (push, pull, fetch may talk to a remote).
const GIT_TIMEOUT: Duration = Duration::from_secs(60);
/// Maximum wire line size for `RESTORE:<b64_meta>:<b64_body>\n` (8 MiB raw -> ~10.7 MiB base64).
const MAX_REMOTE_RESTORE_WIRE_BYTES: usize = 12 * 1024 * 1024;

/// Runs inside an ephemeral, unlabeled helper terminal on the remote host
/// (`argv` contains ONLY this fixed script and a random nonce — ZERO patch
/// bytes or filenames!). Connects locally to that host's own `herdr-core` via
/// `hc connect` (`hello`), announces `READY:<core.id>:<nonce>;`, and waits for
/// the Mac to verify the bound channel's `core.id` before releasing
/// `RESTORE:<b64_meta_json>:<b64_body>\n` over that bound channel.
///
/// Inside that single verified session it confirms `git rev-parse --show-toplevel`
/// matches `worktree`, and either:
/// - stages a wholly discarded untracked file in a private `0600` temp sibling
///   (walking parents with `O_DIRECTORY | O_NOFOLLOW`), applies `fchmod` on
///   that descriptor, `fsync`s, and publishes exclusively with `os.link`
///   without ever exposing a looser mode or overwriting an existing file; or
/// - runs `git apply --check` followed by `git apply`.
///
/// Self-expires in 5 s if never attached (`rm: true`), and exits immediately on
/// `ABORT` over its bound stdin channel so the Mac never calls `hc.kill` on a
/// mutable `alias/tN` address.
const REMOTE_HANDSHAKE_RESTORE_PYTHON: &str = r#"import base64, errno, json, os, select, shutil, stat, subprocess, sys, time, tty, uuid

nonce = sys.argv[1]
MAX_WIRE = 12 * 1024 * 1024

def clean_msg(text):
    return str(text).replace(";", " ").replace("\r", " ").replace("\n", " ").strip()[:400]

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
    emit("ACK:ERR:vcs_error:hc binary not found on remote host;")
    sys.exit(0)

env = os.environ.copy()
env.pop("HC_TERMINAL_SOCKET", None)

def read_core_id():
    proc = subprocess.Popen(
        [hc, "connect"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        bufsize=0,
        env=env,
    )
    try:
        msg = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "hello", "params": {"version": "0.1.0"}}) + "\n"
        proc.stdin.write(msg.encode("utf-8"))
        proc.stdin.flush()
        line = proc.stdout.readline()
        if not line:
            raise RuntimeError("hc connect closed unexpectedly")
        reply = json.loads(line.decode("utf-8"))
        if "error" in reply:
            raise RuntimeError("hc hello failed")
        return (reply.get("result") or {}).get("core", {}).get("id") or ""
    finally:
        try:
            proc.kill()
            proc.wait(timeout=2)
        except Exception:
            pass

O_DIR = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0) | getattr(os, "O_CLOEXEC", 0)
O_NOF = getattr(os, "O_NOFOLLOW", 0)
O_CLO = getattr(os, "O_CLOEXEC", 0)
O_NONB = getattr(os, "O_NONBLOCK", 0)

HFS_IGNORABLE = set(range(0x200C, 0x2010)) | set(range(0x202A, 0x202F)) | set(range(0x206A, 0x2070)) | {0xFEFF, 0x00AD}

def is_protected_vcs_component(name):
    stripped = "".join(ch for ch in name if ord(ch) not in HFS_IGNORABLE)
    trimmed = stripped.rstrip(". ")
    low = trimmed.lower()
    if low in (".git", ".jj"):
        return True
    if low.startswith("git~") and len(low) > 4 and low[4:].isdigit():
        return True
    return False

def dir_has_vcs_marker(dir_fd):
    for marker in (".git", ".jj"):
        try:
            os.lstat(marker, dir_fd=dir_fd)
            return True
        except OSError as e:
            if e.errno not in (errno.ENOENT, errno.ENOTDIR):
                return True
    return False

def is_inside_any_vcs(dir_fd):
    cur = os.dup(dir_fd)
    try:
        while True:
            if dir_has_vcs_marker(cur):
                return True
            cur_st = os.fstat(cur)
            try:
                parent = os.open("..", O_DIR | O_NOF, dir_fd=cur)
            except OSError:
                return True
            p_st = os.fstat(parent)
            if p_st.st_dev == cur_st.st_dev and p_st.st_ino == cur_st.st_ino:
                os.close(parent)
                return False
            os.close(cur)
            cur = parent
    finally:
        os.close(cur)

def open_git_admin_same_dev(root_fd, real_wt, dst_dev):
    try:
        gfd = os.open(".git", O_DIR | O_NOF, dir_fd=root_fd)
        if os.fstat(gfd).st_dev == dst_dev:
            return gfd
        os.close(gfd)
    except OSError:
        pass
    try:
        ffd = os.open(".git", os.O_RDONLY | O_NOF | O_NONB | O_CLO, dir_fd=root_fd)
        try:
            st = os.fstat(ffd)
            if not stat.S_ISREG(st.st_mode):
                return None
            raw = os.read(ffd, 4096).decode("utf-8", "replace")
        finally:
            os.close(ffd)
        first = raw.splitlines()[0] if raw else ""
        if not first.startswith("gitdir:"):
            return None
        gd = first[7:].strip()
        if not gd:
            return None
        cand = gd if os.path.isabs(gd) else os.path.join(real_wt, gd)
        canon = os.path.realpath(cand)
        if ".git" not in canon.split("/"):
            return None
        gfd = os.open(canon, O_DIR | O_NOF)
        if os.fstat(gfd).st_dev == dst_dev:
            return gfd
        os.close(gfd)
    except OSError:
        pass
    return None

def make_private_stage_in(parent_fd):
    uid = os.geteuid()
    for _ in range(32):
        name = f".tempest-restore-stage-{os.getpid()}-{uuid.uuid4().hex[:12]}"
        try:
            os.mkdir(name, 0o700, dir_fd=parent_fd)
        except FileExistsError:
            continue
        except OSError:
            return None
        try:
            sfd = os.open(name, O_DIR | O_NOF, dir_fd=parent_fd)
        except OSError:
            try:
                os.rmdir(name, dir_fd=parent_fd)
            except OSError:
                pass
            return None
        st = os.fstat(sfd)
        if st.st_uid != uid or (st.st_mode & 0o077) != 0:
            os.close(sfd)
            try:
                os.rmdir(name, dir_fd=parent_fd)
            except OSError:
                pass
            return None
        return parent_fd, name, sfd
    return None

def create_private_stage_dir(root_fd, real_wt, dst_dev):
    try:
        pfd = os.open("..", O_DIR | O_NOF, dir_fd=root_fd)
        if os.fstat(pfd).st_dev == dst_dev and not is_inside_any_vcs(pfd):
            made = make_private_stage_in(pfd)
            if made is not None:
                return made
        os.close(pfd)
    except OSError:
        pass
    tmp_cand = os.environ.get("TMPDIR") or "/tmp"
    try:
        tfd = os.open(os.path.realpath(tmp_cand), O_DIR | O_NOF)
        if os.fstat(tfd).st_dev == dst_dev and not is_inside_any_vcs(tfd):
            made = make_private_stage_in(tfd)
            if made is not None:
                return made
        os.close(tfd)
    except OSError:
        pass
    gfd = open_git_admin_same_dev(root_fd, real_wt, dst_dev)
    if gfd is not None:
        made = make_private_stage_in(gfd)
        if made is not None:
            return made
        os.close(gfd)
    raise PermissionError("No VCS-invisible same-filesystem staging directory available.")

def write_exclusive_with_mode(root_path, rel_path, data, mode, expected_gid):
    parts = rel_path.split("/")
    if not parts or any(p in ("", ".", "..") or "\x00" in p or is_protected_vcs_component(p) for p in parts):
        raise ValueError("Refusing unsafe or protected VCS metadata path.")
    root_fd = os.open(root_path, O_DIR)
    cur = os.dup(root_fd)
    try:
        for d in parts[:-1]:
            try:
                nxt = os.open(d, O_DIR | O_NOF, dir_fd=cur)
            except OSError as e:
                if e.errno != errno.ENOENT:
                    if e.errno in (errno.ELOOP, errno.ENOTDIR):
                        raise ValueError("Path traverses a symbolic link or non-directory inside the worktree.")
                    raise
                try:
                    os.mkdir(d, 0o755, dir_fd=cur)
                except FileExistsError:
                    pass
                try:
                    nxt = os.open(d, O_DIR | O_NOF, dir_fd=cur)
                except OSError as e2:
                    if e2.errno in (errno.ELOOP, errno.ENOTDIR):
                        raise ValueError("Path traverses a symbolic link or non-directory inside the worktree.")
                    raise
            os.close(cur)
            cur = nxt
        dst_st = os.fstat(cur)
        dst_dev = dst_st.st_dev
        stage_parent_fd, stage_name, stage_fd = create_private_stage_dir(root_fd, root_path, dst_dev)
        leaf = parts[-1]
        tmp_name = f"restore-{uuid.uuid4().hex[:12]}.tmp"
        fd = -1
        published = False
        try:
            fd = os.open(tmp_name, os.O_WRONLY | os.O_CREAT | os.O_EXCL | O_NOF | O_CLO, 0o600, dir_fd=stage_fd)
            view = memoryview(data)
            written = 0
            while written < len(view):
                n = os.write(fd, view[written:])
                if n <= 0:
                    raise OSError("short write")
                written += n
            mode_clean = mode & 0o777
            if ((mode_clean >> 3) & 0o7) != (mode_clean & 0o7):
                if expected_gid is None:
                    raise PermissionError("Refusing to publish file whose group and other permissions differ because the backup has no recorded original group ID; inspect the patch file to restore manually.")
                req_gid = int(expected_gid)
                cur_gid = os.fstat(fd).st_gid
                if cur_gid != req_gid:
                    try:
                        os.fchown(fd, -1, req_gid)
                    except OSError:
                        pass
                    if os.fstat(fd).st_gid != req_gid:
                        raise PermissionError("Refusing to publish file with group-dependent permissions because staging group does not match required original group.")
            os.fchmod(fd, mode_clean)
            os.fsync(fd)
            try:
                os.link(tmp_name, leaf, src_dir_fd=stage_fd, dst_dir_fd=cur)
                published = True
            except OSError as e:
                if e.errno in (errno.EEXIST, errno.EISDIR):
                    return False
                raise
        finally:
            try:
                os.unlink(tmp_name, dir_fd=stage_fd)
            except OSError:
                pass
            if fd >= 0:
                try:
                    os.close(fd)
                except OSError:
                    pass
            try:
                os.close(stage_fd)
            except OSError:
                pass
            try:
                os.rmdir(stage_name, dir_fd=stage_parent_fd)
            except OSError:
                pass
            try:
                os.close(stage_parent_fd)
            except OSError:
                pass
        if published:
            try:
                os.fsync(cur)
            except OSError:
                pass
        return published
    finally:
        os.close(cur)
        os.close(root_fd)

try:
    core_id = read_core_id()
    emit(f"READY:{core_id}:{nonce};")

    in_buf = bytearray()
    in_deadline = time.monotonic() + 5.0
    extended = False
    line_bytes = None
    while True:
        rem = in_deadline - time.monotonic()
        if rem <= 0:
            sys.exit(0)
        r, _, _ = select.select([0], [], [], rem)
        if not r:
            sys.exit(0)
        chunk = os.read(0, 65536)
        if not chunk:
            sys.exit(0)
        if not extended:
            in_deadline = time.monotonic() + 25.0
            extended = True
        in_buf.extend(chunk)
        if len(in_buf) > MAX_WIRE:
            emit("ACK:ERR:vcs_error:Patch exceeds the remote restore wire limit.;")
            sys.exit(0)
        nl = in_buf.find(b"\n")
        if nl != -1:
            line_bytes = bytes(in_buf[:nl]).strip()
            break

    if not line_bytes or not line_bytes.startswith(b"RESTORE:"):
        sys.exit(0)

    parts = line_bytes[8:].split(b":", 1)
    if len(parts) != 2:
        emit("ACK:ERR:vcs_error:Malformed restore payload.;")
        sys.exit(0)
    meta = json.loads(base64.b64decode(parts[0]).decode("utf-8"))
    body = base64.b64decode(parts[1])

    expected_core_id = meta.get("expected_core_id") or ""
    if not expected_core_id or core_id != expected_core_id:
        emit("ACK:ERR:target_changed:Remote host identity mismatch.;")
        sys.exit(0)

    worktree = meta.get("worktree") or ""
    file_path = meta.get("file_path") or ""
    exclusive_mode = meta.get("exclusive_mode")
    exclusive_gid = meta.get("exclusive_gid")

    if not worktree or not os.path.isabs(worktree):
        emit("ACK:ERR:vcs_error:Invalid remote worktree path.;")
        sys.exit(0)
    real_wt = os.path.realpath(worktree)
    if not os.path.isdir(real_wt):
        emit("ACK:ERR:vcs_error:Remote worktree directory does not exist.;")
        sys.exit(0)
    top_res = subprocess.run(["git", "-C", real_wt, "rev-parse", "--show-toplevel"], capture_output=True)
    if top_res.returncode != 0:
        emit(f"ACK:ERR:vcs_error:{clean_msg(top_res.stderr.decode('utf-8', 'replace') or 'Not a Git repository')};")
        sys.exit(0)
    top = os.path.realpath(top_res.stdout.decode("utf-8", "replace").strip())
    if not top or top != real_wt:
        emit("ACK:ERR:vcs_error:Remote folder is not the Git repository root.;")
        sys.exit(0)

    if exclusive_mode is not None:
        if any(is_protected_vcs_component(p) for p in file_path.split("/")):
            emit("ACK:ERR:vcs_error:Refusing to restore into protected VCS metadata path.;")
            sys.exit(0)
        tracked = subprocess.run(
            [
                "git",
                "-C",
                real_wt,
                "--literal-pathspecs",
                "-c",
                "color.ui=never",
                "-c",
                "core.quotePath=false",
                "ls-files",
                "--error-unmatch",
                "--",
                file_path,
            ],
            capture_output=True,
        )
        if tracked.returncode == 0:
            emit("ACK:ERR:does_not_apply:File is already tracked in Git.;")
            sys.exit(0)
        if tracked.returncode != 1:
            emit(f"ACK:ERR:vcs_error:{clean_msg(tracked.stderr.decode('utf-8', 'replace') or 'git ls-files failed')};")
            sys.exit(0)
        mode_int = int(exclusive_mode) & 0o777
        if not write_exclusive_with_mode(real_wt, file_path, body, mode_int, exclusive_gid):
            emit("ACK:ERR:does_not_apply:File already exists in the working tree.;")
            sys.exit(0)
        emit(f"ACK:OK:{mode_int:04o};")
        sys.exit(0)

    chk = subprocess.run(
        ["git", "-C", real_wt, "apply", "--check", "--whitespace=nowarn"],
        input=body,
        capture_output=True,
    )
    if chk.returncode != 0:
        detail = clean_msg(chk.stderr.decode("utf-8", "replace") or chk.stdout.decode("utf-8", "replace"))
        emit(f"ACK:ERR:does_not_apply:{detail};")
        sys.exit(0)
    app = subprocess.run(
        ["git", "-C", real_wt, "apply", "--whitespace=nowarn"],
        input=body,
        capture_output=True,
    )
    if app.returncode != 0:
        detail = clean_msg(app.stderr.decode("utf-8", "replace") or app.stdout.decode("utf-8", "replace"))
        emit(f"ACK:ERR:does_not_apply:{detail};")
        sys.exit(0)
    emit("ACK:OK:;")
except Exception as e:
    emit(f"ACK:ERR:vcs_error:{clean_msg(e)};")
"#;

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

enum RestoreHelperEvent {
    Ready { core_id: String, nonce: String },
    AckOk { mode_octal: String },
    AckErr { code: String, message: String },
    Closed,
}

struct RestoreHelperSink {
    buf: String,
    tx: std::sync::mpsc::Sender<RestoreHelperEvent>,
    sent_ready: bool,
    sent_ack: bool,
}

impl RestoreHelperSink {
    fn new() -> (Self, std::sync::mpsc::Receiver<RestoreHelperEvent>) {
        let (tx, rx) = std::sync::mpsc::channel();
        (Self { buf: String::new(), tx, sent_ready: false, sent_ack: false }, rx)
    }

    fn scan(&mut self) {
        let clean = strip_ansi_csi(&self.buf);
        if !self.sent_ready
            && let Some(pos) = clean.find("READY:")
            && let Some(end) = clean[pos..].find(';')
        {
            let body = &clean[pos + 6..pos + end];
            if let Some((core_id, nonce)) = body.split_once(':') {
                self.sent_ready = true;
                let _ = self.tx.send(RestoreHelperEvent::Ready {
                    core_id: core_id.trim().to_owned(),
                    nonce: nonce.trim().to_owned(),
                });
            }
        }
        if !self.sent_ack
            && let Some(pos) = clean.find("ACK:")
            && let Some(end) = clean[pos..].find(';')
        {
            let body = &clean[pos + 4..pos + end];
            self.sent_ack = true;
            if let Some(rest) = body.strip_prefix("OK:") {
                let _ =
                    self.tx.send(RestoreHelperEvent::AckOk { mode_octal: rest.trim().to_owned() });
            } else if body == "OK" {
                let _ = self.tx.send(RestoreHelperEvent::AckOk { mode_octal: String::new() });
            } else if let Some(rest) = body.strip_prefix("ERR:") {
                let (code, message) = rest.split_once(':').unwrap_or((rest, ""));
                let _ = self.tx.send(RestoreHelperEvent::AckErr {
                    code: code.trim().to_owned(),
                    message: tempest_core::redact::without_secrets_in_output_with_path_headers(
                        message.trim(),
                    ),
                });
            }
        }
    }
}

impl AttachSink for RestoreHelperSink {
    fn data(&mut self, bytes: &[u8]) {
        self.buf.push_str(&String::from_utf8_lossy(bytes));
        self.scan();
    }

    fn closed(&mut self, _: Value) {
        self.scan();
        let _ = self.tx.send(RestoreHelperEvent::Closed);
    }
}

/// Two-phase bound-channel helper for remote hunk discard:
/// 1. Connects to local `hc connect` (`hello`) and announces `READY:<core.id>:<nonce>;`.
/// 2. Receives `READ:<b64_req_json>\n`, verifies `rev-parse --show-toplevel == worktree`,
///    reads the live working file (descriptor-relative `O_DIRECTORY|O_NOFOLLOW|O_NONBLOCK`)
///    and live Git diff/status/attributes from THIS exact core, and emits `READ_OK:<b64_json>;`.
/// 3. Waits for the Mac to verify the fingerprint, build the exact discard patch,
///    stamp `# Machine-Id: <core.id>`, save & fsync the local backup durably on
///    disk, and send `APPLY:<b64_patch_bytes>\n` (or `ABORT\n`) over THIS SAME
///    bound channel.
/// 4. Runs `git apply --whitespace=nowarn --reverse` on THIS exact core and emits `ACK:OK;`.
const REMOTE_HANDSHAKE_DISCARD_PYTHON: &str = r#"import base64, errno, json, os, select, shutil, stat, subprocess, sys, time, tty

nonce = sys.argv[1]
MAX_WIRE = 12 * 1024 * 1024

def clean_msg(text):
    return str(text).replace(";", " ").replace("\r", " ").replace("\n", " ").strip()[:400]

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
    emit("ACK:ERR:hc binary not found on remote host;")
    sys.exit(0)

env = os.environ.copy()
env.pop("HC_TERMINAL_SOCKET", None)

def read_core_id():
    proc = subprocess.Popen(
        [hc, "connect"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        bufsize=0,
        env=env,
    )
    try:
        msg = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "hello", "params": {"version": "0.1.0"}}) + "\n"
        proc.stdin.write(msg.encode("utf-8"))
        proc.stdin.flush()
        line = proc.stdout.readline()
        if not line:
            raise RuntimeError("hc connect closed unexpectedly")
        reply = json.loads(line.decode("utf-8"))
        if "error" in reply:
            raise RuntimeError("hc hello failed")
        return (reply.get("result") or {}).get("core", {}).get("id") or ""
    finally:
        try:
            proc.kill()
            proc.wait(timeout=2)
        except Exception:
            pass

def read_line(in_buf, initial_timeout, active_timeout):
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
        if len(in_buf) > MAX_WIRE:
            raise ValueError("Payload exceeds remote wire limit.")

O_DIR = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0) | getattr(os, "O_CLOEXEC", 0)
O_NOF = getattr(os, "O_NOFOLLOW", 0)
O_CLO = getattr(os, "O_CLOEXEC", 0)
O_NONB = getattr(os, "O_NONBLOCK", 0)

def read_contained_file(root_path, rel_path, max_bytes):
    parts = rel_path.split("/")
    if not parts or any(p in ("", ".", "..") or "\x00" in p for p in parts):
        raise ValueError("Path escapes the worktree.")
    cur = os.open(root_path, O_DIR)
    try:
        for d in parts[:-1]:
            try:
                nxt = os.open(d, O_DIR | O_NOF, dir_fd=cur)
            except OSError as e:
                if e.errno == errno.ENOENT:
                    return False, b"", None, None
                if e.errno in (errno.ELOOP, errno.ENOTDIR):
                    raise ValueError("Refusing to read through a symbolic link.")
                raise
            os.close(cur)
            cur = nxt
        try:
            fd = os.open(parts[-1], os.O_RDONLY | O_NOF | O_NONB | O_CLO, dir_fd=cur)
        except OSError as e:
            if e.errno == errno.ENOENT:
                return False, b"", None, None
            if e.errno == errno.ELOOP:
                raise ValueError("Refusing to read through a symbolic link.")
            raise
        try:
            st = os.fstat(fd)
            if not stat.S_ISREG(st.st_mode):
                raise ValueError("Cannot diff a non-regular file.")
            if st.st_size > max_bytes:
                raise ValueError(f"{rel_path} is too large to diff.")
            chunks = []
            total = 0
            while True:
                b = os.read(fd, 65536)
                if not b:
                    break
                total += len(b)
                if total > max_bytes:
                    raise ValueError(f"{rel_path} is too large to diff.")
                chunks.append(b)
            return True, b"".join(chunks), st.st_mode & 0o777, st.st_gid
        finally:
            os.close(fd)
    finally:
        os.close(cur)

def run_git(real_wt, args, stdin_bytes=None):
    cmd = ["git", "-C", real_wt, "--literal-pathspecs", "-c", "color.ui=never", "-c", "core.quotePath=false"] + args
    return subprocess.run(cmd, input=stdin_bytes, capture_output=True)

try:
    core_id = read_core_id()
    emit(f"READY:{core_id}:{nonce};")

    in_buf = bytearray()
    line1 = read_line(in_buf, 5.0, 20.0)
    if not line1 or not line1.startswith(b"READ:"):
        sys.exit(0)
    req = json.loads(base64.b64decode(line1[5:]).decode("utf-8"))
    worktree = req.get("worktree") or ""
    file_path = req.get("path") or ""
    old_path = req.get("old_path")
    staged = bool(req.get("staged", False))
    untracked = bool(req.get("untracked", False))
    preview_only = bool(req.get("preview_only", False))
    pause_before_hash = bool(req.get("pause_before_hash", False))
    max_bytes = int(req.get("max_bytes", 8 * 1024 * 1024))

    if not worktree or not os.path.isabs(worktree):
        emit("READ_ERR:Invalid remote worktree path.;")
        sys.exit(0)
    real_wt = os.path.realpath(worktree)
    if not os.path.isdir(real_wt):
        emit("READ_ERR:Remote worktree directory does not exist.;")
        sys.exit(0)
    top_res = subprocess.run(["git", "-C", real_wt, "rev-parse", "--show-toplevel"], capture_output=True)
    if top_res.returncode != 0:
        emit(f"READ_ERR:{clean_msg(top_res.stderr.decode('utf-8', 'replace') or 'Not a Git repository')};")
        sys.exit(0)
    top = os.path.realpath(top_res.stdout.decode("utf-8", "replace").strip())
    if not top or top != real_wt:
        emit("READ_ERR:Remote folder is not the Git repository root.;")
        sys.exit(0)

    found, file_bytes, mode, gid = (False, b"", None, None)
    if not staged:
        found, file_bytes, mode, gid = read_contained_file(real_wt, file_path, max_bytes)
    if untracked and not staged:
        st_res = run_git(real_wt, ["status", "--porcelain=v2", "--untracked-files=all", "-z", "--", file_path])
        if st_res.returncode != 0:
            emit(f"READ_ERR:{clean_msg(st_res.stderr.decode('utf-8', 'replace') or 'git status failed')};")
            sys.exit(0)
        attr_res = run_git(real_wt, ["check-attr", "-z", "diff", "filter", "working-tree-encoding", "ident", "--", file_path])
        if attr_res.returncode != 0:
            emit(f"READ_ERR:{clean_msg(attr_res.stderr.decode('utf-8', 'replace') or 'git check-attr failed')};")
            sys.exit(0)
        raw_hash = ""
        clean_hash = ""
        lf_hash = ""
        needs_hash = False
        if found and (b"\r" in file_bytes) and (b"\x00" not in file_bytes):
            try:
                file_bytes.decode("utf-8")
                needs_hash = True
            except UnicodeDecodeError:
                needs_hash = False
        if needs_hash:
            if pause_before_hash:
                emit("HASH_READY:;")
                go_line = read_line(in_buf, 10.0, 10.0)
                if not go_line or go_line != b"HASH_GO":
                    sys.exit(0)
            h_raw = run_git(real_wt, ["hash-object", "--stdin", "--no-filters"], file_bytes)
            h_clean = run_git(real_wt, ["hash-object", "--stdin", f"--path={file_path}"], file_bytes)
            if h_raw.returncode != 0 or h_clean.returncode != 0:
                emit("READ_ERR:git hash-object failed;")
                sys.exit(0)
            raw_hash = h_raw.stdout.decode("utf-8", "replace").strip()
            clean_hash = h_clean.stdout.decode("utf-8", "replace").strip()
            if raw_hash != clean_hash:
                lf_bytes = file_bytes.replace(b"\r\n", b"\n")
                h_lf = run_git(real_wt, ["hash-object", "--stdin", "--no-filters"], lf_bytes)
                if h_lf.returncode != 0:
                    emit("READ_ERR:git hash-object failed;")
                    sys.exit(0)
                lf_hash = h_lf.stdout.decode("utf-8", "replace").strip()
        resp = {
            "untracked": True,
            "found": found,
            "status_z_b64": base64.b64encode(st_res.stdout).decode("ascii"),
            "attr_z_b64": base64.b64encode(attr_res.stdout).decode("ascii"),
            "bytes_b64": base64.b64encode(file_bytes).decode("ascii") if found else "",
            "mode": mode,
            "gid": gid,
            "raw_hash": raw_hash,
            "clean_hash": clean_hash,
            "lf_hash": lf_hash,
        }
    else:
        if staged:
            diff_args = ["diff", "--cached", "-M", "--no-ext-diff", "--no-textconv", "--src-prefix=a/", "--dst-prefix=b/", "-U3", "--"]
            if old_path and old_path != file_path:
                diff_args.append(old_path)
            diff_args.append(file_path)
        else:
            diff_args = ["diff", "--no-ext-diff", "--no-textconv", "--src-prefix=a/", "--dst-prefix=b/", "-U3", "--", file_path]
        diff_res = run_git(real_wt, diff_args)
        if diff_res.returncode != 0:
            emit(f"READ_ERR:{clean_msg(diff_res.stderr.decode('utf-8', 'replace') or 'git diff failed')};")
            sys.exit(0)
        if len(diff_res.stdout) > max_bytes:
            emit("READ_ERR:Diff is too large to display.;")
            sys.exit(0)
        resp = {
            "untracked": False,
            "diff_b64": base64.b64encode(diff_res.stdout).decode("ascii"),
        }

    resp_b64 = base64.b64encode(json.dumps(resp).encode("utf-8")).decode("ascii")
    emit(f"READ_OK:{resp_b64};")
    if preview_only:
        sys.exit(0)

    # Wait on THIS SAME bound session for `APPLY:<b64_patch>\n` or `ABORT\n`.
    line2 = read_line(in_buf, 20.0, 25.0)
    if not line2 or not line2.startswith(b"APPLY:"):
        sys.exit(0)
    patch_bytes = base64.b64decode(line2[6:])
    app = run_git(real_wt, ["apply", "--whitespace=nowarn", "--reverse"], patch_bytes)
    if app.returncode != 0:
        detail = clean_msg(app.stderr.decode("utf-8", "replace") or app.stdout.decode("utf-8", "replace") or "git apply --reverse failed")
        emit(f"ACK:ERR:{detail};")
        sys.exit(0)
    emit("ACK:OK;")
except Exception as e:
    emit(f"ACK:ERR:{clean_msg(e)};")
"#;

enum DiscardHelperEvent {
    Ready { core_id: String, nonce: String },
    HashReady,
    ReadOk { payload_b64: String },
    ReadErr { message: String },
    AckOk,
    AckErr { message: String },
    Closed,
}

struct DiscardHelperSink {
    buf: String,
    tx: std::sync::mpsc::Sender<DiscardHelperEvent>,
    sent_ready: bool,
    sent_hash_ready: bool,
    sent_read: bool,
    sent_ack: bool,
}

impl DiscardHelperSink {
    fn new() -> (Self, std::sync::mpsc::Receiver<DiscardHelperEvent>) {
        let (tx, rx) = std::sync::mpsc::channel();
        (
            Self {
                buf: String::new(),
                tx,
                sent_ready: false,
                sent_hash_ready: false,
                sent_read: false,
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
            if let Some((core_id, nonce)) = body.split_once(':') {
                self.sent_ready = true;
                let _ = self.tx.send(DiscardHelperEvent::Ready {
                    core_id: core_id.trim().to_owned(),
                    nonce: nonce.trim().to_owned(),
                });
            }
        }
        if !self.sent_hash_ready && clean.contains("HASH_READY:;") {
            self.sent_hash_ready = true;
            let _ = self.tx.send(DiscardHelperEvent::HashReady);
        }
        if !self.sent_read {
            if let Some(pos) = clean.find("READ_OK:")
                && let Some(end) = clean[pos..].find(';')
            {
                self.sent_read = true;
                let _ = self.tx.send(DiscardHelperEvent::ReadOk {
                    payload_b64: clean[pos + 8..pos + end].trim().to_owned(),
                });
            } else if let Some(pos) = clean.find("READ_ERR:")
                && let Some(end) = clean[pos..].find(';')
            {
                self.sent_read = true;
                let _ = self.tx.send(DiscardHelperEvent::ReadErr {
                    message: tempest_core::redact::without_secrets_in_output_with_path_headers(
                        clean[pos + 9..pos + end].trim(),
                    ),
                });
            }
        }
        if !self.sent_ack
            && let Some(pos) = clean.find("ACK:")
            && let Some(end) = clean[pos..].find(';')
        {
            let body = &clean[pos + 4..pos + end];
            self.sent_ack = true;
            if body == "OK" {
                let _ = self.tx.send(DiscardHelperEvent::AckOk);
            } else if let Some(msg) = body.strip_prefix("ERR:") {
                let _ = self.tx.send(DiscardHelperEvent::AckErr {
                    message: tempest_core::redact::without_secrets_in_output_with_path_headers(
                        msg.trim(),
                    ),
                });
            }
        }
    }
}

impl AttachSink for DiscardHelperSink {
    fn data(&mut self, bytes: &[u8]) {
        self.buf.push_str(&String::from_utf8_lossy(bytes));
        self.scan();
    }

    fn closed(&mut self, _: Value) {
        self.scan();
        let _ = self.tx.send(DiscardHelperEvent::Closed);
    }
}

fn parse_untracked_options_from_raw(
    raw_attrs: &[u8],
    raw_hash: &str,
    clean_hash: &str,
    lf_hash: &str,
) -> UntrackedPatchOptions {
    let mut diff_attr = "unspecified";
    let mut filter_attr = "unspecified";
    let mut encoding_attr = "unspecified";
    let mut ident_attr = "unspecified";
    let mut parts = raw_attrs.split(|&b| b == 0);
    let _ = parts.next_back();
    while let (Some(_path), Some(attr), Some(val)) = (parts.next(), parts.next(), parts.next()) {
        let Ok(attr_s) = std::str::from_utf8(attr) else { continue };
        let Ok(val_s) = std::str::from_utf8(val) else { continue };
        match attr_s {
            "diff" => diff_attr = val_s,
            "filter" => filter_attr = val_s,
            "working-tree-encoding" => encoding_attr = val_s,
            "ident" => ident_attr = val_s,
            _ => {}
        }
    }
    if diff_attr == "unset" {
        return UntrackedPatchOptions {
            force_binary: true,
            clean_eol_lf: false,
            whole_file_only_reason: None,
        };
    }
    if !matches!(filter_attr, "unspecified" | "unset") {
        return UntrackedPatchOptions {
            force_binary: false,
            clean_eol_lf: false,
            whole_file_only_reason: Some(format!(
                "This untracked file uses Git clean filter “{filter_attr}” — stage it as a whole file instead."
            )),
        };
    }
    if !matches!(encoding_attr, "unspecified" | "unset") {
        return UntrackedPatchOptions {
            force_binary: false,
            clean_eol_lf: false,
            whole_file_only_reason: Some(format!(
                "This untracked file uses working-tree-encoding “{encoding_attr}” — stage it as a whole file instead."
            )),
        };
    }
    if ident_attr == "set" {
        return UntrackedPatchOptions {
            force_binary: false,
            clean_eol_lf: false,
            whole_file_only_reason: Some(
                "This untracked file uses the Git ident attribute — stage it as a whole file instead."
                    .to_owned(),
            ),
        };
    }
    if raw_hash == clean_hash {
        UntrackedPatchOptions {
            force_binary: false,
            clean_eol_lf: false,
            whole_file_only_reason: None,
        }
    } else if !lf_hash.is_empty() && lf_hash == clean_hash {
        UntrackedPatchOptions {
            force_binary: false,
            clean_eol_lf: true,
            whole_file_only_reason: None,
        }
    } else {
        UntrackedPatchOptions {
            force_binary: false,
            clean_eol_lf: false,
            whole_file_only_reason: Some(
                "This untracked file requires Git clean conversion — stage it as a whole file instead."
                    .to_owned(),
            ),
        }
    }
}

/// What to say of an error of herdr-core's. Its own words can have an address in
/// them, or a folder named after one, or headers/tokens, and so secrets.
pub fn hc_error(machine: &str, error: HcError) -> String {
    match error.kind() {
        Some("unavailable") => format!("{machine} is out of reach."),
        Some("machine_unknown") => format!("{machine} is no longer one of the hosts."),
        Some("not_found") => "Not found".to_owned(),
        Some("not_text") => "This file is not text.".to_owned(),
        _ => tempest_core::hosts::shown_reason(&error.to_string()),
    }
}

fn stderr_reason(stderr: &[u8]) -> String {
    tempest_core::redact::without_secrets_in_output_with_path_headers(&String::from_utf8_lossy(
        stderr,
    ))
    .trim()
    .to_owned()
}

fn shown_path(path: &str) -> String {
    tempest_core::redact::without_secrets_in_plain_path(path)
}

fn complete_stderr_bytes(stderr: &[u8], truncated: bool) -> &[u8] {
    if !truncated {
        return stderr;
    }
    match stderr.iter().rposition(|&b| b == b'\n') {
        Some(nl) => &stderr[..=nl],
        None => &[],
    }
}

/// Version identity of a remote file: exact POSIX `cksum` (`"<crc> <len>"`)
/// computed from the bytes read or written, plus a lightweight `stat` stamp
/// (`"mtime:size:inode"` or `"missing"`) for background polling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteStamp {
    pub cksum: String,
    pub stat: Option<String>,
}

/// Outcome of a remote file read distinguishing confirmed absence from
/// transient transport, permission, or binary/size errors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteReadError {
    Missing,
    Other(String),
}

/// Outcome of a guarded remote file save.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteWriteError {
    ChangedOnDisk,
    MissingOnDisk,
    PermissionDenied,
    Other(String),
}

/// Read an entire UTF-8 text file via paged `file.read` calls up to
/// [`MAX_REMOTE_BYTES`] raw bytes, so files with heavy JSON escaping that fit
/// within the 8 MiB `file.write` cap can always be reopened.
fn read_text_paged_checked(
    client: &HcClient,
    machine: &str,
    remote_path: &str,
) -> Result<String, RemoteReadError> {
    let mut text = String::new();
    let mut offset: Option<usize> = None;
    loop {
        let out = client.file_read_range(Some(machine), remote_path, None, offset, None).map_err(
            |error| {
                if error.kind() == Some("not_found") {
                    RemoteReadError::Missing
                } else {
                    RemoteReadError::Other(hc_error(machine, error))
                }
            },
        )?;
        if text.len().saturating_add(out.text.len()) > MAX_REMOTE_BYTES {
            return Err(RemoteReadError::Other(
                "This file is too large to open here (over 8 MB).".to_owned(),
            ));
        }
        text.push_str(&out.text);
        if !out.is_truncated() {
            return Ok(text);
        }
        let next = out.last.saturating_add(1);
        // Guard against a zero-progress page (e.g. a single >8 MB line).
        if offset.is_some_and(|prev| next <= prev) || out.last == 0 {
            return Err(RemoteReadError::Other(
                "This file is too large to open here (over 8 MB).".to_owned(),
            ));
        }
        offset = Some(next);
    }
}

fn read_text_paged(client: &HcClient, machine: &str, remote_path: &str) -> Result<String, String> {
    read_text_paged_checked(client, machine, remote_path).map_err(|err| match err {
        RemoteReadError::Missing => "Not found".to_owned(),
        RemoteReadError::Other(msg) => msg,
    })
}

/// Filesystem operations on one remote machine reached through herdr-core.
/// The underlying [`HcClient`] is shared behind a lock so reconnecting to
/// herdr-core updates open views without losing their state.
#[derive(Clone)]
pub struct HostFs {
    client: Arc<RwLock<HcClient>>,
    machine: String,
}

impl HostFs {
    pub fn new(client: HcClient, machine: impl Into<String>) -> Self {
        Self { client: Arc::new(RwLock::new(client.posix_only())), machine: machine.into() }
    }

    pub fn machine(&self) -> &str {
        &self.machine
    }

    /// Swap in a freshly connected client after local herdr-core restarts.
    pub fn rebind_client(&self, client: HcClient) {
        *self.client.write() = client.posix_only();
    }

    fn client(&self) -> HcClient {
        self.client.read().clone()
    }

    fn exec_sh(
        &self,
        script: &str,
        args: &[&str],
        cwd: Option<&str>,
    ) -> Result<tempest_hc::ExecOutput, HcError> {
        let mut argv = Vec::with_capacity(args.len() + 4);
        argv.extend(["/bin/sh", "-c", script, "_"]);
        argv.extend_from_slice(args);
        self.client().exec_argv(Some(&self.machine), &argv, cwd, &BTreeMap::new(), None, FS_TIMEOUT)
    }

    /// List one directory on the host. Entry `full_path`s are host paths
    /// (`ssh://<machine>/<absolute>`). Marks `DEFAULT_IGNORED_DIRS` and, when
    /// inside a Git repository, `.gitignore` matches. Rejects truncated output.
    pub fn list_dir(
        &self,
        remote_dir: &str,
        remote_worktree: &str,
    ) -> Result<Vec<DirEntry>, FsError> {
        let dir_host_path = hosts::host_path(&self.machine, remote_dir)
            .ok_or_else(|| FsError::Other("Invalid remote path".to_owned()))?;
        let out = self
            .exec_sh(LIST_DIR_SCRIPT, &[remote_dir], None)
            .map_err(|error| FsError::Other(hc_error(&self.machine, error)))?;
        if out.timed_out {
            return Err(FsError::Other(format!(
                "Listing {} on {} timed out.",
                shown_path(remote_dir),
                self.machine
            )));
        }
        if out.truncated {
            return Err(FsError::Other(format!(
                "Directory listing for {} was too large to display.",
                shown_path(remote_dir)
            )));
        }
        match out.code {
            Some(0) => {}
            Some(2) => return Err(FsError::NotFound),
            Some(3) => return Err(FsError::NotADirectory),
            Some(4) => return Err(FsError::Permission),
            _ => {
                let reason = stderr_reason(&out.stderr);
                return Err(FsError::Other(if reason.is_empty() {
                    format!("Could not list {}", shown_path(remote_dir))
                } else {
                    reason
                }));
            }
        }
        let raw_entries =
            hosts::parse_remote_dir_listing(&out.stdout, &dir_host_path, &HashSet::new());
        let ignored = self.git_ignored_names(remote_dir, remote_worktree, &raw_entries);
        if ignored.is_empty() {
            return Ok(raw_entries);
        }
        Ok(hosts::parse_remote_dir_listing(&out.stdout, &dir_host_path, &ignored))
    }

    /// Ask `git check-ignore` on the host which of `entries` in `remote_dir`
    /// are ignored. Returns an empty set outside a git repository or on error.
    fn git_ignored_names(
        &self,
        remote_dir: &str,
        remote_worktree: &str,
        entries: &[DirEntry],
    ) -> HashSet<String> {
        if entries.is_empty() {
            return HashSet::new();
        }
        let worktree_trimmed = remote_worktree.trim_end_matches('/');
        let dir_trimmed = remote_dir.trim_end_matches('/');
        let rel_prefix = if dir_trimmed == worktree_trimmed {
            ""
        } else if let Some(rest) =
            dir_trimmed.strip_prefix(worktree_trimmed).and_then(|r| r.strip_prefix('/'))
        {
            rest
        } else {
            return HashSet::new();
        };
        let mut stdin = Vec::new();
        for entry in entries {
            if !rel_prefix.is_empty() {
                stdin.extend_from_slice(rel_prefix.as_bytes());
                stdin.push(b'/');
            }
            stdin.extend_from_slice(entry.name.as_bytes());
            stdin.push(0);
        }
        let Ok(out) = self.client().exec_argv(
            Some(&self.machine),
            &["git", "check-ignore", "-z", "--stdin"],
            Some(remote_worktree),
            &BTreeMap::new(),
            Some(&stdin),
            FS_TIMEOUT,
        ) else {
            return HashSet::new();
        };
        if out.code != Some(0) || out.timed_out || out.truncated {
            return HashSet::new();
        }
        hosts::parse_nul_paths(&out.stdout)
            .into_iter()
            .filter_map(|path| {
                let name = if rel_prefix.is_empty() {
                    path
                } else {
                    path.strip_prefix(&format!("{rel_prefix}/"))?.to_owned()
                };
                (!name.is_empty()).then_some(name)
            })
            .collect()
    }

    /// Create an empty file in `remote_dir` inside `remote_worktree`,
    /// refusing ancestor symlinks. Returns its host path (`ssh://...`).
    pub fn create_file(
        &self,
        remote_worktree: &str,
        remote_dir: &str,
        name: &str,
    ) -> Result<String, FsError> {
        self.create_entry(remote_worktree, remote_dir, name, false)
    }

    /// Create a subdirectory in `remote_dir` inside `remote_worktree`,
    /// refusing ancestor symlinks. Returns its host path (`ssh://...`).
    pub fn create_directory(
        &self,
        remote_worktree: &str,
        remote_dir: &str,
        name: &str,
    ) -> Result<String, FsError> {
        self.create_entry(remote_worktree, remote_dir, name, true)
    }

    fn create_entry(
        &self,
        remote_worktree: &str,
        remote_dir: &str,
        name: &str,
        folder: bool,
    ) -> Result<String, FsError> {
        file_tree::validate_name(name)?;
        let Some(root_host) = hosts::host_path(&self.machine, remote_worktree) else {
            return Err(FsError::Other("Invalid remote worktree".to_owned()));
        };
        let target = hosts::join_remote_path(remote_dir, name);
        let Some(target_host) = hosts::host_path(&self.machine, &target) else {
            return Err(FsError::Other("Invalid remote path".to_owned()));
        };
        let Some(relative) = hosts::host_relative_path(&root_host, &target_host) else {
            return Err(FsError::Other("Refusing to create outside the worktree.".to_owned()));
        };
        let script = if folder { CREATE_DIR_SCRIPT } else { CREATE_FILE_SCRIPT };
        let out = self
            .exec_sh(script, &[remote_worktree, relative], None)
            .map_err(|error| FsError::Other(hc_error(&self.machine, error)))?;
        if out.timed_out {
            return Err(FsError::Other(format!("Timed out creating {name} on {}.", self.machine)));
        }
        match out.code {
            Some(0) => Ok(target_host),
            Some(2) => Err(FsError::NotFound),
            Some(17) => Err(FsError::Exists(if folder {
                "A file or folder with that name exists"
            } else {
                "File already exists"
            })),
            Some(18) => {
                Err(FsError::Other("Refusing to create inside a symbolic link.".to_owned()))
            }
            Some(22) => Err(FsError::InvalidName("Invalid path")),
            _ => {
                let reason = stderr_reason(&out.stderr);
                Err(FsError::Other(if reason.is_empty() {
                    "Could not create entry".to_owned()
                } else {
                    reason
                }))
            }
        }
    }

    /// Permanently remove a file, symlink, or directory strictly inside
    /// `remote_worktree`, refusing ancestor symlinks so removal cannot escape
    /// the folder.
    pub fn delete_entry(&self, remote_path: &str, remote_worktree: &str) -> Result<(), FsError> {
        let Some(root_host) = hosts::host_path(&self.machine, remote_worktree) else {
            return Err(FsError::Other("Invalid remote worktree".to_owned()));
        };
        let Some(target_host) = hosts::host_path(&self.machine, remote_path) else {
            return Err(FsError::Other("Invalid remote path".to_owned()));
        };
        let Some(relative) = hosts::host_relative_path(&root_host, &target_host) else {
            return Err(FsError::Other("Refusing to delete outside the worktree.".to_owned()));
        };
        let out = self
            .exec_sh(CONTAINED_DELETE_SCRIPT, &[remote_worktree, relative], None)
            .map_err(|error| FsError::Other(hc_error(&self.machine, error)))?;
        if out.timed_out {
            return Err(FsError::Other(format!("Timed out deleting on {}.", self.machine)));
        }
        match out.code {
            Some(0) => Ok(()),
            Some(2) => Err(FsError::NotFound),
            Some(18) => {
                Err(FsError::Other("Refusing to delete through a symbolic link.".to_owned()))
            }
            Some(22) => Err(FsError::Other("Refusing to delete outside the worktree.".to_owned())),
            _ => {
                let reason = stderr_reason(&out.stderr);
                Err(FsError::Other(if reason.is_empty() {
                    "Delete failed".to_owned()
                } else {
                    reason
                }))
            }
        }
    }

    /// Run a `/bin/sh` script that only reads, and give all it printed.
    pub fn run_script(&self, script: &str, args: &[&str]) -> Result<Vec<u8>, String> {
        let out = self.exec_sh(script, args, None).map_err(|e| hc_error(&self.machine, e))?;
        if out.timed_out {
            return Err(format!("{} took too long to answer.", self.machine));
        }
        if !out.succeeded() || out.truncated {
            return Err(format!("{} could not read it.", self.machine));
        }
        Ok(out.stdout)
    }

    /// Read a regular file strictly inside `remote_worktree` on the host using
    /// a descriptor-relative reader (`O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK`)
    /// rooted at `remote_worktree`, refusing ancestor or final symlinks,
    /// non-regular files (such as FIFOs or directories), permission errors
    /// (kept distinct from `NotFound`), and files exceeding `max_bytes`.
    pub fn read_contained_regular_file(
        &self,
        remote_worktree: &str,
        rel_path: &str,
        max_bytes: u64,
    ) -> Result<ContainedFileRead, String> {
        self.read_contained_regular_file_script(
            CONTAINED_READ_PYTHON,
            remote_worktree,
            rel_path,
            max_bytes,
        )
    }

    pub fn read_contained_regular_file_script(
        &self,
        script: &str,
        remote_worktree: &str,
        rel_path: &str,
        max_bytes: u64,
    ) -> Result<ContainedFileRead, String> {
        let cap_str = max_bytes.to_string();
        let argv = ["python3", "-c", script, remote_worktree, rel_path, &cap_str];
        let out = self
            .client()
            .exec_argv(Some(&self.machine), &argv, None, &BTreeMap::new(), None, FS_TIMEOUT)
            .map_err(|error| hc_error(&self.machine, error))?;
        if out.timed_out {
            return Err(format!("Timed out reading {} on {}.", shown_path(rel_path), self.machine));
        }
        match out.code {
            Some(0) => {
                if out.truncated || out.stdout.len() as u64 > max_bytes {
                    return Err(format!(
                        "{} is too large to diff (exceeds {} MB).",
                        shown_path(rel_path),
                        (max_bytes / (1024 * 1024)).max(1)
                    ));
                }
                Ok(ContainedFileRead::Contents(String::from_utf8_lossy(&out.stdout).into_owned()))
            }
            Some(2) => Ok(ContainedFileRead::NotFound),
            Some(13) => Err(format!(
                "Permission denied reading {} on {}.",
                shown_path(rel_path),
                self.machine
            )),
            Some(18) => Err("Refusing to read through a symbolic link.".to_owned()),
            Some(21) => Err("Cannot diff a non-regular file.".to_owned()),
            Some(22) => Err("Path escapes the worktree.".to_owned()),
            Some(27) => Err(format!(
                "{} is too large to diff (exceeds {} MB).",
                shown_path(rel_path),
                (max_bytes / (1024 * 1024)).max(1)
            )),
            Some(127) => {
                Err(format!("python3 is required on {} for safe file reads.", self.machine))
            }
            _ => {
                let reason = stderr_reason(&out.stderr);
                Err(if reason.is_empty() {
                    format!("Could not read {} on {}.", shown_path(rel_path), self.machine)
                } else {
                    reason
                })
            }
        }
    }

    /// Read a text file on the host (paged up to 8 MiB raw) and return both
    /// its text and a [`RemoteStamp`] whose checksum is computed from the exact
    /// bytes read (eliminating read-vs-stat races).
    pub fn read_file(&self, remote_path: &str) -> Result<(String, RemoteStamp), String> {
        self.read_file_checked(remote_path).map_err(|err| match err {
            RemoteReadError::Missing => "Not found".to_owned(),
            RemoteReadError::Other(msg) => msg,
        })
    }

    /// Variant of [`Self::read_file`] that distinguishes confirmed absence
    /// (`RemoteReadError::Missing`) from transient/permission/binary failures.
    pub fn read_file_checked(
        &self,
        remote_path: &str,
    ) -> Result<(String, RemoteStamp), RemoteReadError> {
        let text = read_text_paged_checked(&self.client(), &self.machine, remote_path)?;
        let cksum = hosts::posix_cksum(text.as_bytes());
        let stat = self.file_stat(remote_path);
        Ok((text, RemoteStamp { cksum, stat }))
    }

    /// Lightweight change stamp (`"mtime:size:inode"`, or `"missing"` when
    /// absent) for background polling. Returns `None` on transient errors.
    pub fn file_stat(&self, remote_path: &str) -> Option<String> {
        let out = self.exec_sh(STAT_SCRIPT, &[remote_path], None).ok()?;
        if out.timed_out {
            return None;
        }
        match out.code {
            Some(0) => {
                let stamp = out.text();
                (!stamp.is_empty()).then_some(stamp)
            }
            Some(2) => Some("missing".to_owned()),
            _ => None,
        }
    }

    /// Atomically write `bytes` to `remote_path` through `file.write` after
    /// verifying on the host that the file is writable, not a dangling link,
    /// and (when `expected_cksum` is `Some`) still has the exact POSIX `cksum`
    /// last read or written. Any check timeout or unexpected failure aborts the
    /// write.
    pub fn write_file_checked(
        &self,
        remote_path: &str,
        bytes: &[u8],
        expected_cksum: Option<&str>,
    ) -> Result<RemoteStamp, RemoteWriteError> {
        if bytes.len() > MAX_REMOTE_BYTES {
            return Err(RemoteWriteError::Other(format!(
                "This file is too large to save on {} (over 8 MB).",
                self.machine
            )));
        }
        // When recreating a file that was confirmed absent (`"MISSING"`), write
        // and publish it in a single atomic no-replace RPC (`os.link`) so a
        // competing file created meanwhile can never be silently overwritten.
        if expected_cksum == Some("MISSING") {
            return self.write_file_exclusive_script(CREATE_EXCLUSIVE_PYTHON, remote_path, bytes);
        }
        let check = self
            .exec_sh(PRE_SAVE_CHECK_SCRIPT, &[remote_path, expected_cksum.unwrap_or("")], None)
            .map_err(|error| RemoteWriteError::Other(hc_error(&self.machine, error)))?;
        if check.timed_out {
            return Err(RemoteWriteError::Other(format!(
                "Timed out checking file state on {}.",
                self.machine
            )));
        }
        match check.code {
            Some(0) => {}
            Some(13) => return Err(RemoteWriteError::PermissionDenied),
            Some(21) => {
                return Err(RemoteWriteError::Other("Target is not a regular file.".to_owned()));
            }
            Some(41) => return Err(RemoteWriteError::ChangedOnDisk),
            Some(44) => return Err(RemoteWriteError::MissingOnDisk),
            Some(45) => {
                return Err(RemoteWriteError::Other(
                    "Refusing to write through a dangling symbolic link.".to_owned(),
                ));
            }
            _ => {
                let reason = stderr_reason(&check.stderr);
                return Err(RemoteWriteError::Other(if reason.is_empty() {
                    format!("Could not verify file state on {}.", self.machine)
                } else {
                    reason
                }));
            }
        }
        self.client()
            .file_write(Some(&self.machine), remote_path, None, bytes)
            .map_err(|error| RemoteWriteError::Other(hc_error(&self.machine, error)))?;
        Ok(RemoteStamp { cksum: hosts::posix_cksum(bytes), stat: self.file_stat(remote_path) })
    }

    pub(crate) fn write_file_exclusive_script(
        &self,
        script: &str,
        remote_path: &str,
        bytes: &[u8],
    ) -> Result<RemoteStamp, RemoteWriteError> {
        let argv = ["python3", "-c", script, remote_path];
        let out = self
            .client()
            .exec_argv(Some(&self.machine), &argv, None, &BTreeMap::new(), Some(bytes), FS_TIMEOUT)
            .map_err(|error| RemoteWriteError::Other(hc_error(&self.machine, error)))?;
        if out.timed_out {
            return Err(RemoteWriteError::Other(format!(
                "Timed out creating {} on {}.",
                shown_path(remote_path),
                self.machine
            )));
        }
        match out.code {
            Some(0) => Ok(RemoteStamp {
                cksum: hosts::posix_cksum(bytes),
                stat: self.file_stat(remote_path),
            }),
            Some(13) => Err(RemoteWriteError::PermissionDenied),
            Some(17) => Err(RemoteWriteError::ChangedOnDisk),
            Some(45) => Err(RemoteWriteError::Other(
                "Refusing to write through a dangling symbolic link.".to_owned(),
            )),
            Some(127) => Err(RemoteWriteError::Other(format!(
                "python3 is required on {} for safe file recreation.",
                self.machine
            ))),
            _ => {
                let reason = stderr_reason(&out.stderr);
                Err(RemoteWriteError::Other(if reason.is_empty() {
                    format!("Could not create {} on {}.", shown_path(remote_path), self.machine)
                } else {
                    reason
                }))
            }
        }
    }

    /// The file's last committed version on the host, for editor gutter marks.
    pub fn committed_content(&self, remote_file: &str) -> Option<String> {
        let slash = remote_file.rfind('/')?;
        let dir = if slash == 0 { "/" } else { &remote_file[..slash] };
        let name = &remote_file[slash + 1..];
        if name.is_empty() {
            return None;
        }
        let spec = format!("HEAD:./{name}");
        let out = self
            .client()
            .exec_argv(
                Some(&self.machine),
                &["git", "--literal-pathspecs", "show", &spec],
                Some(dir),
                &BTreeMap::new(),
                None,
                FS_TIMEOUT,
            )
            .ok()?;
        let code = out.code?;
        if out.timed_out || out.truncated {
            return None;
        }
        vcs::parse_committed_output(
            code,
            String::from_utf8_lossy(&out.stdout).into_owned(),
            &String::from_utf8_lossy(&out.stderr),
        )
    }

    /// Resolve a remote path through symlinks for Git Annotate without
    /// stripping trailing whitespace from filenames and working even on hosts
    /// without `python3`.
    fn resolve_remote_blame_path(pinned: &PinnedHostIdentity, remote_file: &str) -> String {
        const RESOLVE_BLAME_TARGET_SCRIPT: &str = r#"
target="$1"
if command -v python3 >/dev/null 2>&1; then
  exec python3 -c 'import os, sys; sys.stdout.write(os.path.realpath(sys.argv[1]) + "\n")' "$target"
fi
if command -v realpath >/dev/null 2>&1; then
  if out=$(realpath -- "$target" 2>/dev/null); then
    printf '%s\n' "$out"
    exit 0
  fi
fi
cur="$target"
hops=0
while [ -L "$cur" ] && [ "$hops" -lt 40 ]; do
  link=$(readlink -- "$cur" 2>/dev/null) || break
  case "$link" in
    /*) cur="$link" ;;
    *) cur="$(dirname -- "$cur")/$link" ;;
  esac
  hops=$((hops + 1))
done
if [ -d "$cur" ]; then
  (cd -- "$cur" 2>/dev/null && pwd -P) && exit 0
fi
dir=$(dirname -- "$cur")
base=$(basename -- "$cur")
if [ -d "$dir" ]; then
  real_dir=$(cd -- "$dir" 2>/dev/null && pwd -P) || exit 1
  if [ "$real_dir" = "/" ]; then
    printf '/%s\n' "$base"
  else
    printf '%s/%s\n' "$real_dir" "$base"
  fi
  exit 0
fi
exit 1
"#;
        pinned
            .exec_sh(RESOLVE_BLAME_TARGET_SCRIPT, &[remote_file], None)
            .ok()
            .filter(|out| out.succeeded() && !out.truncated)
            .map(|out| {
                let raw = String::from_utf8_lossy(&out.stdout);
                raw.strip_suffix('\n').unwrap_or(&raw).to_owned()
            })
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| remote_file.to_owned())
    }

    /// Run `git blame --porcelain` on a file on this SSH host for Git Annotate.
    pub fn git_blame(
        &self,
        remote_file: &str,
        contents: Option<&[u8]>,
    ) -> Result<vcs::git_blame::BlameFile, vcs::git_blame::BlameError> {
        use vcs::git_blame::{BlameError, interpret_blame_error, parse_blame_porcelain};
        if contents.is_some_and(|bytes| bytes.len() > MAX_REMOTE_BYTES) {
            return Err(BlameError::TooLarge);
        }
        // Pin host identity across canonicalize -> blame so an alias rebinding
        // or host replacement cannot receive unsaved buffer bytes.
        let pinned = self.pin_identity().map_err(BlameError::Failed)?;
        // Resolve tracked symlinks so git blame compares target text against
        // the target file's history instead of the 1-line symlink blob.
        let resolved = Self::resolve_remote_blame_path(&pinned, remote_file);
        pinned.verify().map_err(BlameError::Failed)?;
        let slash = resolved.rfind('/').ok_or(BlameError::NotAGitRepo)?;
        let dir = if slash == 0 { "/" } else { &resolved[..slash] };
        let name = &resolved[slash + 1..];
        if name.is_empty() {
            return Err(BlameError::Failed("Invalid remote file path.".to_owned()));
        }
        let target = format!("./{name}");
        let mut argv = vec!["git", "--literal-pathspecs", "blame", "--porcelain"];
        if contents.is_some() {
            argv.extend(["--contents", "-"]);
        }
        argv.extend(["--", &target]);
        let out = pinned
            .client
            .exec_argv(
                Some(&pinned.machine),
                &argv,
                Some(dir),
                &BTreeMap::new(),
                contents,
                GIT_TIMEOUT,
            )
            .map_err(|err| BlameError::Failed(hc_error(&pinned.machine, err)))?;
        pinned.verify().map_err(BlameError::Failed)?;
        if out.timed_out {
            return Err(BlameError::Failed("git blame timed out on remote host.".to_owned()));
        }
        if out.truncated {
            return Err(BlameError::TooLarge);
        }
        let code = out.code.unwrap_or(-1);
        if code != 0 {
            return Err(interpret_blame_error(code, &String::from_utf8_lossy(&out.stderr)));
        }
        parse_blame_porcelain(&out.stdout)
    }

    /// Fetch the full commit message for `hash` in the remote repository containing `remote_file`.
    pub fn git_commit_message(
        &self,
        remote_file: &str,
        hash: &str,
    ) -> Result<String, vcs::git_blame::BlameError> {
        use vcs::git_blame::{BlameError, MAX_COMMIT_MESSAGE_BYTES, is_full_blame_hash};
        if !is_full_blame_hash(hash) || hash.bytes().all(|b| b == b'0') {
            return Err(BlameError::Failed("Invalid commit hash.".to_owned()));
        }
        let pinned = self.pin_identity().map_err(BlameError::Failed)?;
        let resolved = Self::resolve_remote_blame_path(&pinned, remote_file);
        pinned.verify().map_err(BlameError::Failed)?;
        let slash = resolved.rfind('/').ok_or(BlameError::NotAGitRepo)?;
        let dir = if slash == 0 { "/" } else { &resolved[..slash] };
        let out = pinned
            .client
            .exec_argv(
                Some(&pinned.machine),
                &["git", "--literal-pathspecs", "show", "--no-patch", "--format=%B", hash, "--"],
                Some(dir),
                &BTreeMap::new(),
                None,
                FS_TIMEOUT,
            )
            .map_err(|err| BlameError::Failed(hc_error(&pinned.machine, err)))?;
        pinned.verify().map_err(BlameError::Failed)?;
        if out.timed_out {
            return Err(BlameError::Failed("git show timed out on remote host.".to_owned()));
        }
        if out.truncated || out.stdout.len() as u64 > MAX_COMMIT_MESSAGE_BYTES {
            return Err(BlameError::TooLarge);
        }
        let code = out.code.unwrap_or(-1);
        if code != 0 {
            let msg = stderr_reason(&out.stderr);
            return Err(BlameError::Failed(if msg.is_empty() {
                format!("git show failed (exit {code}).")
            } else {
                msg
            }));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    /// Relative paths of files under `remote_worktree` for "Go to File".
    pub fn list_files(&self, remote_worktree: &str) -> Vec<String> {
        let Ok(out) = self.exec_sh(LIST_FILES_SCRIPT, &[], Some(remote_worktree)) else {
            return Vec::new();
        };
        if !out.succeeded() {
            return Vec::new();
        }
        hosts::parse_remote_file_list(&out.stdout, MAX_FILES)
    }

    /// Resolve a clicked file link or file path on this SSH host without
    /// truncating basename scans at `MAX_FILES` or accepting deleted Git index
    /// entries, reporting transport/timeout failures via [`ResolvedFile::Error`].
    pub fn resolve_file_link(
        &self,
        file: &tempest_core::file_links::FileRef,
        remote_cwd: Option<&str>,
        remote_worktree: &str,
    ) -> tempest_core::file_links::ResolvedFile {
        use tempest_core::file_links::{ResolvedFile, remote_candidate_paths};

        const PROBE_SCRIPT: &str = "\
resolve_abs() {
  d=$(dirname -- \"$1\")
  b=$(basename -- \"$1\")
  (cd -P -- \"$d\" 2>/dev/null && printf '%s/%s' \"$(pwd -P)\" \"$b\")
}
for p in \"$@\"; do
  case \"$p\" in
    \"~\") p=\"$HOME\" ;;
    \"~/\"*) p=\"$HOME/${p#\"~/\"}\" ;;
  esac
  if [ -f \"$p\" ]; then
    case \"$p\" in
      *\"/..\"*|*\"/..\") resolve_abs \"$p\" || printf '%s' \"$p\" ;;
      *) printf '%s' \"$p\" ;;
    esac
    exit 0
  fi
done
for p in \"$@\"; do
  case \"$p\" in
    \"~\") p=\"$HOME\" ;;
    \"~/\"*) p=\"$HOME/${p#\"~/\"}\" ;;
  esac
  if [ -d \"$p\" ]; then
    case \"$p\" in
      *\"/..\"*|*\"/..\") (cd -P -- \"$p\" 2>/dev/null && printf '%s' \"$(pwd -P)\") || printf '%s' \"$p\" ;;
      *) printf '%s' \"$p\" ;;
    esac
    exit 21
  fi
done
exit 2";

        const FILTER_REGULAR_FILES_SCRIPT: &str = "\
for p in \"$@\"; do
  if [ -f \"$p\" ]; then
    printf '%s\\0' \"$p\"
  fi
done";

        let candidates = remote_candidate_paths(file, remote_cwd, remote_worktree);
        if !candidates.is_empty() {
            let refs: Vec<&str> = candidates.iter().map(String::as_str).collect();
            let cwd = (!remote_worktree.is_empty()).then_some(remote_worktree);
            match self.exec_sh(PROBE_SCRIPT, &refs, cwd) {
                Err(err) => {
                    return ResolvedFile::Error(format!(
                        "Could not check file on {}: {}",
                        self.machine,
                        hc_error(&self.machine, err)
                    ));
                }
                Ok(out) if out.timed_out => {
                    return ResolvedFile::Error(format!(
                        "Timed out checking file on {}.",
                        self.machine
                    ));
                }
                Ok(out) => {
                    let text = String::from_utf8_lossy(&out.stdout).into_owned();
                    match out.code {
                        Some(0) if !text.is_empty() => {
                            let norm = tempest_core::file_links::normalize_posix_path(&text);
                            if tempest_core::file_links::is_device_path(&norm) {
                                return ResolvedFile::NotFound(file.path.clone());
                            }
                            if let Some(hp) = hosts::host_path(&self.machine, &norm) {
                                return ResolvedFile::Found(hp);
                            }
                        }
                        Some(21) if !text.is_empty() => {
                            let norm = tempest_core::file_links::normalize_posix_path(&text);
                            let hp = hosts::host_path(&self.machine, &norm).unwrap_or(norm);
                            return ResolvedFile::Directory(hp);
                        }
                        Some(2) => {}
                        _ => {
                            let detail = stderr_reason(&out.stderr);
                            let msg = if detail.is_empty() {
                                format!("Could not check file on {}.", self.machine)
                            } else {
                                format!("Could not check file on {}: {detail}", self.machine)
                            };
                            return ResolvedFile::Error(msg);
                        }
                    }
                }
            }
        }

        let raw = file.path.trim();
        if !raw.is_empty()
            && !raw.contains('/')
            && raw != "."
            && raw != ".."
            && !remote_worktree.is_empty()
        {
            let list_out = match self.exec_sh(LIST_FILES_SCRIPT, &[], Some(remote_worktree)) {
                Err(err) => {
                    return ResolvedFile::Error(format!(
                        "Could not search files on {}: {}",
                        self.machine,
                        hc_error(&self.machine, err)
                    ));
                }
                Ok(out) if out.timed_out => {
                    return ResolvedFile::Error(format!(
                        "Timed out searching files on {}.",
                        self.machine
                    ));
                }
                Ok(out) if out.truncated => {
                    return ResolvedFile::Error(format!(
                        "Repository on {} has too many files to disambiguate “{raw}” by name alone; include its folder path.",
                        self.machine
                    ));
                }
                Ok(out) if !out.succeeded() => {
                    return ResolvedFile::Error(format!(
                        "Could not search files on {}.",
                        self.machine
                    ));
                }
                Ok(out) => out,
            };

            let candidates: Vec<String> =
                hosts::parse_remote_file_list(&list_out.stdout, usize::MAX)
                    .into_iter()
                    .filter(|rel| rel.rsplit('/').next().unwrap_or(rel) == raw)
                    .collect();

            if candidates.len() > 512 {
                return ResolvedFile::Ambiguous { name: raw.to_owned(), count: candidates.len() };
            }
            if !candidates.is_empty() {
                // Verify each basename candidate is an existing regular file on disk
                // (excluding deleted `git ls-files --cached` entries, gitlinks, and
                // directory symlinks).
                let full_candidates: Vec<String> = candidates
                    .iter()
                    .map(|rel| hosts::join_remote_path(remote_worktree, rel))
                    .collect();
                let refs: Vec<&str> = full_candidates.iter().map(String::as_str).collect();
                match self.exec_sh(FILTER_REGULAR_FILES_SCRIPT, &refs, Some(remote_worktree)) {
                    Err(err) => {
                        return ResolvedFile::Error(format!(
                            "Could not check file on {}: {}",
                            self.machine,
                            hc_error(&self.machine, err)
                        ));
                    }
                    Ok(out) if out.timed_out || !out.succeeded() => {
                        return ResolvedFile::Error(format!(
                            "Could not check file on {}.",
                            self.machine
                        ));
                    }
                    Ok(out) => {
                        let existing: Vec<String> = out
                            .stdout
                            .split(|&b| b == 0)
                            .filter(|s| !s.is_empty())
                            .filter_map(|s| std::str::from_utf8(s).ok())
                            .map(tempest_core::file_links::normalize_posix_path)
                            .filter(|p| !tempest_core::file_links::is_device_path(p))
                            .collect();
                        if existing.len() == 1 {
                            if let Some(hp) = hosts::host_path(&self.machine, &existing[0]) {
                                return ResolvedFile::Found(hp);
                            }
                        } else if existing.len() > 1 {
                            return ResolvedFile::Ambiguous {
                                name: raw.to_owned(),
                                count: existing.len(),
                            };
                        }
                    }
                }
            }
        }

        ResolvedFile::NotFound(file.path.clone())
    }

    /// The build files scripts are found from, in a folder on the host: one
    /// call to learn which are there (and the host's system), then one read
    /// of each build file.
    pub fn build_files(&self, remote_worktree: &str) -> Result<BuildFiles, String> {
        let names: Vec<&str> =
            scripts::BUILD_FILES.iter().chain(scripts::MARKER_FILES.iter()).copied().collect();
        let out = self
            .exec_sh(scripts::PRESENT_FILES_SCRIPT, &names, Some(remote_worktree))
            .map_err(|error| hc_error(&self.machine, error))?;
        if out.timed_out || !out.succeeded() {
            return Err(format!(
                "Could not look in {} on {}.",
                shown_path(remote_worktree),
                self.machine
            ));
        }
        let listing = String::from_utf8_lossy(&out.stdout);
        // Only what was asked about.
        let (os, present) = scripts::read_listing(&listing);
        let mut files = BuildFiles { os, ..BuildFiles::default() };
        for name in present {
            files.present.insert(name.to_owned());
            if !scripts::is_build_file(name) {
                continue;
            }
            let path = hosts::join_remote_path(remote_worktree, name);
            // One that cannot be read as text (a directory of that name,
            // gone since, too large) is passed over, as it is here.
            match read_text_paged_checked(&self.client(), &self.machine, &path) {
                Ok(text) => {
                    files.texts.insert(name.to_owned(), text);
                }
                Err(_) => {
                    files.present.remove(name);
                }
            }
        }
        Ok(files)
    }

    /// The `owner/name` of each of a host folder's Git remotes, as a script
    /// is told them in `REMOTE_REPOS`. None when it has none or is not a
    /// repository.
    pub fn remote_repos(&self, remote_worktree: &str) -> Vec<String> {
        let argv = ["git", "remote", "-v"];
        let Ok(out) = self.client().exec_argv(
            Some(&self.machine),
            &argv,
            Some(remote_worktree),
            &BTreeMap::new(),
            None,
            FS_TIMEOUT,
        ) else {
            return Vec::new();
        };
        if !out.succeeded() {
            return Vec::new();
        }
        tempest_core::worktree::parse_remote_slugs(&String::from_utf8_lossy(&out.stdout))
    }

    /// Find in Files under `remote_worktree`, run whole on the host. Match
    /// paths are host paths (`ssh://<machine>/<absolute>`). Blocks; run it
    /// off the main thread.
    pub fn search(&self, remote_worktree: &str, query: &find_in_files::Query) -> SearchResult {
        if query.text.trim().is_empty() {
            return SearchResult::default();
        }
        let Some(root) = hosts::host_path(&self.machine, remote_worktree) else {
            return SearchResult {
                error: Some("Not a folder on a host".into()),
                ..Default::default()
            };
        };
        let script = find_in_files::host_search_script();
        let mut argv = vec!["/bin/sh", "-c", script.as_str(), "_"];
        argv.extend(find_in_files::host_search_args(query));
        let out = match self.client().exec_argv(
            Some(&self.machine),
            &argv,
            Some(remote_worktree),
            &BTreeMap::new(),
            None,
            SEARCH_TIMEOUT,
        ) {
            Ok(out) => out,
            Err(error) => {
                return SearchResult {
                    error: Some(hc_error(&self.machine, error)),
                    ..Default::default()
                };
            }
        };
        let stderr = complete_stderr_bytes(&out.stderr, out.truncated);
        let mut result = find_in_files::parse_host_search(&out.stdout, stderr, query);
        if out.timed_out {
            if result.matches.is_empty() {
                result.error = Some("The search took too long on the host.".into());
            }
            result.truncated = true;
        }
        result.truncated |= out.truncated;
        if result.matches.is_empty() && result.truncated && result.error.is_none() {
            result.error =
                Some("The search was cut short before any match came back; narrow it.".into());
        }
        for found in &mut result.matches {
            found.file_path = hosts::join_host_path(&root, &found.file_path);
        }
        result
    }

    /// Capture the live immutable identity (`id` and `target`) of this host on
    /// the current `HcClient`. Multi-step operations (format probe -> run, or
    /// LSP workspace rename locate -> read -> apply -> restore) pin this once
    /// and fail closed if the alias is disconnected, rebound, or replaced.
    pub fn pin_identity(&self) -> Result<PinnedHostIdentity, String> {
        let client = self.client();
        let machines = client.machines().map_err(|error| {
            format!("Could not verify {}: {}", self.machine, hc_error(&self.machine, error))
        })?;
        let found = machines
            .into_iter()
            .find(|m| m.name == self.machine && m.is_connected() && !m.id.is_empty())
            .ok_or_else(|| format!("Could not verify SSH host identity for {}", self.machine))?;
        Ok(PinnedHostIdentity {
            client,
            machine: self.machine.clone(),
            machine_id: found.id,
            target: found.target,
        })
    }

    /// Probe `.editorconfig`, formatter config files, and candidate formatter
    /// binaries on this host in a single `machine.exec` call.
    pub fn probe_format_env(
        &self,
        remote_file: &str,
        remote_worktree: &str,
        language_id: &str,
        extra_path: Option<&str>,
    ) -> Result<RemoteFormatEnv, String> {
        let pinned = self.pin_identity()?;
        let spec = tempest_core::formatters::host_probe_spec(language_id);
        let exist_arg = spec.exist_names.join("\n");
        let read_arg = spec.read_names.join("\n");
        let bin_arg = spec
            .binaries
            .iter()
            .map(|(bin, prefer)| format!("{bin}:{}", if *prefer { "1" } else { "0" }))
            .collect::<Vec<_>>()
            .join("\n");
        let extra = extra_path.unwrap_or_default();

        let out = pinned
            .exec_sh(
                PROBE_FORMAT_ENV_SCRIPT,
                &[remote_file, remote_worktree, extra, &exist_arg, &read_arg, &bin_arg],
                Some(remote_worktree),
            )
            .map_err(|err| {
                format!(
                    "Could not reach {} to format: {}",
                    self.machine,
                    hc_error(&self.machine, err)
                )
            })?;
        pinned.verify()?;
        if out.timed_out {
            return Err(format!("Timed out checking formatters on {}", self.machine));
        }
        if out.truncated {
            return Err(format!("Formatter probe output exceeded limit on {}", self.machine));
        }
        if !out.succeeded() {
            let detail = stderr_reason(&out.stderr);
            return Err(if detail.is_empty() {
                format!("Could not check formatters on {}", self.machine)
            } else {
                format!("Could not check formatters on {}: {detail}", self.machine)
            });
        }
        let mut env = RemoteFormatEnv {
            pinned,
            search_path: String::new(),
            binaries: std::collections::HashMap::new(),
            existing_files: HashSet::new(),
            file_heads: std::collections::HashMap::new(),
        };
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let mut parts = line.split('\t');
            match parts.next() {
                Some("P") => {
                    if let Some(b64) = parts.next()
                        && let Some(bytes) = base64_decode(b64)
                        && let Ok(path) = String::from_utf8(bytes)
                    {
                        env.search_path = path;
                    }
                }
                Some("B") => {
                    if let (Some(name_b64), Some(resolved_b64)) = (parts.next(), parts.next())
                        && let Some(name_bytes) = base64_decode(name_b64)
                        && let Ok(name) = String::from_utf8(name_bytes)
                        && let Some(resolved_bytes) = base64_decode(resolved_b64)
                        && let Ok(resolved) = String::from_utf8(resolved_bytes)
                        && !name.is_empty()
                        && !resolved.is_empty()
                    {
                        env.binaries.insert(name, resolved);
                    }
                }
                Some("F") => {
                    if let Some(b64) = parts.next()
                        && let Some(bytes) = base64_decode(b64)
                        && let Ok(path) = String::from_utf8(bytes)
                    {
                        env.existing_files.insert(std::path::PathBuf::from(path));
                    }
                }
                Some("R") => {
                    if let (Some(path_b64), Some(head_b64)) = (parts.next(), parts.next())
                        && let Some(path_bytes) = base64_decode(path_b64)
                        && let Ok(path) = String::from_utf8(path_bytes)
                        && let Some(head) = base64_decode(head_b64)
                    {
                        let pb = std::path::PathBuf::from(path);
                        env.existing_files.insert(pb.clone());
                        env.file_heads.insert(pb, head);
                    }
                }
                _ => {}
            }
        }
        Ok(env)
    }

    /// Resolve a remote path's canonical realpath (or nearest canonical
    /// ancestor + tail for a not-yet-created file) on this host.
    pub fn canonicalize_path(&self, remote_path: &str) -> Option<String> {
        let out = self.exec_sh(CANONICALIZE_ONE_SCRIPT, &[remote_path], None).ok()?;
        if !out.succeeded() || out.truncated {
            return None;
        }
        let text = out.text();
        (!text.is_empty()).then_some(text)
    }

    /// Canonicalize `remote_worktree` and each existing path in `remote_paths`
    /// in a single `machine.exec` call on this host (for workspace-edit
    /// containment checks during LSP rename).
    pub fn canonicalize_paths(
        &self,
        remote_worktree: &str,
        remote_paths: &[String],
    ) -> Result<(String, Vec<Option<String>>), String> {
        self.pin_identity()?.canonicalize_paths(remote_worktree, remote_paths)
    }
}

/// One file in a remote LSP workspace edit (rename / code action).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteWorkspaceEditFile {
    /// Relative path inside the canonical remote worktree (no `..` or leading `/`).
    pub rel_path: String,
    /// Exact UTF-8 text read before the edit.
    pub before: String,
    /// Exact UTF-8 text to write.
    pub after: String,
}

/// Failure from applying a remote workspace edit, with every relative path
/// that was (or may have been) left modified on the remote host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteWorkspaceEditError {
    pub why: String,
    pub left_changed: Vec<String>,
}

/// Snapshot of a connected SSH machine's immutable identity (`id` + `target`)
/// on a specific `HcClient`. Fails closed on every step if the alias is
/// disconnected, rebound to a different machine, or replaced.
#[derive(Clone)]
pub struct PinnedHostIdentity {
    client: HcClient,
    machine: String,
    machine_id: String,
    target: String,
}

impl PinnedHostIdentity {
    pub fn machine(&self) -> &str {
        &self.machine
    }

    pub fn machine_id(&self) -> &str {
        &self.machine_id
    }

    /// Confirm the alias on the pinned `HcClient` is still connected to the
    /// exact same `machine_id` and `target`.
    pub fn verify(&self) -> Result<(), String> {
        let machines = self.client.machines().map_err(|error| {
            format!("Could not verify {}: {}", self.machine, hc_error(&self.machine, error))
        })?;
        let still_same = machines.iter().any(|m| {
            m.name == self.machine
                && m.is_connected()
                && m.id == self.machine_id
                && m.target == self.target
        });
        if !still_same {
            return Err(format!("SSH host {} changed or disconnected; aborted", self.machine));
        }
        Ok(())
    }

    fn exec_sh(
        &self,
        script: &str,
        args: &[&str],
        cwd: Option<&str>,
    ) -> Result<tempest_hc::ExecOutput, HcError> {
        let mut argv: Vec<&str> = Vec::with_capacity(4 + args.len());
        argv.push("sh");
        argv.push("-c");
        argv.push(script);
        argv.push("_tempest");
        argv.extend_from_slice(args);
        self.client.exec_argv(Some(&self.machine), &argv, cwd, &BTreeMap::new(), None, FS_TIMEOUT)
    }

    /// Canonicalize `remote_worktree` and each existing path in `remote_paths`
    /// on the pinned host.
    pub fn canonicalize_paths(
        &self,
        remote_worktree: &str,
        remote_paths: &[String],
    ) -> Result<(String, Vec<Option<String>>), String> {
        self.verify()?;
        let mut args: Vec<&str> = Vec::with_capacity(1 + remote_paths.len());
        args.push(remote_worktree);
        for p in remote_paths {
            args.push(p.as_str());
        }
        let out = self.exec_sh(CANONICALIZE_MANY_SCRIPT, &args, None).map_err(|err| {
            format!(
                "Could not verify remote paths on {}: {}",
                self.machine,
                hc_error(&self.machine, err)
            )
        })?;
        self.verify()?;
        if !out.succeeded() || out.truncated {
            return Err("the remote worktree's folder is not there".to_owned());
        }
        let mut lines =
            String::from_utf8_lossy(&out.stdout).lines().map(str::to_owned).collect::<Vec<_>>();
        if lines.len() != 1 + remote_paths.len() {
            return Err("Could not verify remote paths on the host".to_owned());
        }
        let decode_ok = |line: &str| -> Option<String> {
            let b64 = line.strip_prefix("OK:")?;
            let bytes = base64_decode(b64)?;
            let text = String::from_utf8(bytes).ok()?;
            (!text.is_empty()).then_some(text)
        };
        let root_line = lines.remove(0);
        let root = decode_ok(&root_line)
            .ok_or_else(|| "the remote worktree's folder is not there".to_owned())?;
        let mut resolved = Vec::with_capacity(remote_paths.len());
        for line in lines {
            resolved.push(decode_ok(&line));
        }
        Ok((root, resolved))
    }

    /// Read a regular UTF-8 file strictly inside `canonical_root` on the pinned
    /// host using `O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK`, refusing symlinks,
    /// escapes, non-regular files, and non-UTF-8 files.
    pub fn read_contained_text(
        &self,
        canonical_root: &str,
        rel_path: &str,
    ) -> Result<String, String> {
        self.verify()?;
        let cap_str = MAX_REMOTE_BYTES.to_string();
        let argv = ["python3", "-c", CONTAINED_READ_PYTHON, canonical_root, rel_path, &cap_str];
        let out = self
            .client
            .exec_argv(Some(&self.machine), &argv, None, &BTreeMap::new(), None, FS_TIMEOUT)
            .map_err(|error| hc_error(&self.machine, error))?;
        self.verify()?;
        if out.timed_out {
            return Err(format!("Timed out reading {} on {}.", shown_path(rel_path), self.machine));
        }
        match out.code {
            Some(0) => {
                if out.truncated || out.stdout.len() > MAX_REMOTE_BYTES {
                    return Err(format!(
                        "{} is too large (exceeds {} MB).",
                        shown_path(rel_path),
                        (MAX_REMOTE_BYTES / (1024 * 1024)).max(1)
                    ));
                }
                String::from_utf8(out.stdout)
                    .map_err(|_| format!("{} is not valid UTF-8 text.", shown_path(rel_path)))
            }
            Some(2) => Err(format!("{} is not there.", shown_path(rel_path))),
            Some(13) => Err(format!(
                "Permission denied reading {} on {}.",
                shown_path(rel_path),
                self.machine
            )),
            Some(18) => Err("Refusing to read through a symbolic link.".to_owned()),
            Some(21) => Err("Cannot edit a non-regular file.".to_owned()),
            Some(22) => Err("Path escapes the worktree.".to_owned()),
            Some(27) => Err(format!(
                "{} is too large (exceeds {} MB).",
                shown_path(rel_path),
                (MAX_REMOTE_BYTES / (1024 * 1024)).max(1)
            )),
            Some(127) => {
                Err(format!("python3 is required on {} for safe remote edits.", self.machine))
            }
            _ => {
                let reason = stderr_reason(&out.stderr);
                Err(if reason.is_empty() {
                    format!("Could not read {} on {}.", shown_path(rel_path), self.machine)
                } else {
                    reason
                })
            }
        }
    }

    /// Atomically apply `files` strictly inside `canonical_root` in a single
    /// descriptor-guarded (`O_DIRECTORY | O_NOFOLLOW`) RPC on the pinned host.
    ///
    /// Phase 1 validates every file is a regular, writable, non-symlink file
    /// whose bytes match `before`. Phase 2 writes temp siblings in each held
    /// parent `dir_fd`, preserves mode, `fsync`s, re-checks `before`, and
    /// `os.replace`s; on any mid-batch failure it rolls back earlier writes
    /// inside the same `root_fd`. If the RPC itself fails/times out after
    /// dispatch, all target paths are conservatively reported in `left_changed`.
    pub fn apply_workspace_edits(
        &self,
        canonical_root: &str,
        files: &[RemoteWorkspaceEditFile],
    ) -> Result<(), RemoteWorkspaceEditError> {
        if files.is_empty() {
            return Ok(());
        }
        if let Err(why) = self.verify() {
            return Err(RemoteWorkspaceEditError { why, left_changed: Vec::new() });
        }
        let all_rels = || files.iter().map(|f| f.rel_path.clone()).collect::<Vec<_>>();
        let payload = json!({
            "mode": "apply",
            "root": canonical_root,
            "max_bytes": MAX_REMOTE_BYTES,
            "files": files
                .iter()
                .map(|f| json!({
                    "rel": f.rel_path,
                    "expected_b64": base64_encode(f.before.as_bytes()),
                    "target_b64": base64_encode(f.after.as_bytes()),
                }))
                .collect::<Vec<_>>(),
        });
        let stdin = serde_json::to_vec(&payload).map_err(|err| RemoteWorkspaceEditError {
            why: format!("Could not encode remote edits: {err}"),
            left_changed: Vec::new(),
        })?;
        let argv = ["python3", "-c", REMOTE_WORKSPACE_EDIT_PYTHON];
        let out = match self.client.exec_argv(
            Some(&self.machine),
            &argv,
            None,
            &BTreeMap::new(),
            Some(&stdin),
            FS_TIMEOUT,
        ) {
            Ok(out) => out,
            Err(err) => {
                return Err(RemoteWorkspaceEditError {
                    why: hc_error(&self.machine, err),
                    left_changed: all_rels(),
                });
            }
        };
        if out.timed_out {
            return Err(RemoteWorkspaceEditError {
                why: format!("Timed out applying edits on {}", self.machine),
                left_changed: all_rels(),
            });
        }
        if out.code != Some(0) {
            let detail = stderr_reason(&out.stderr);
            let why = if out.code == Some(127) {
                format!("python3 is required on {} for safe remote edits", self.machine)
            } else if detail.is_empty() {
                format!("Could not apply edits on {}", self.machine)
            } else {
                detail
            };
            return Err(RemoteWorkspaceEditError { why, left_changed: all_rels() });
        }
        let Ok(reply) = serde_json::from_slice::<Value>(&out.stdout) else {
            return Err(RemoteWorkspaceEditError {
                why: format!("Unexpected response applying edits on {}", self.machine),
                left_changed: all_rels(),
            });
        };
        if reply.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(());
        }
        let why = reply
            .get("why")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("could not apply remote edits")
            .to_owned();
        let left_changed = reply
            .get("left_changed")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>())
            .unwrap_or_else(all_rels);
        Err(RemoteWorkspaceEditError { why, left_changed })
    }

    /// Descriptor-guarded rollback of previously applied remote workspace
    /// edits (replaces each file whose bytes still match `after` back to
    /// `before`). Returns every relative path that could not be confirmed
    /// restored.
    pub fn restore_workspace_edits(
        &self,
        canonical_root: &str,
        files: &[RemoteWorkspaceEditFile],
    ) -> Vec<String> {
        if files.is_empty() {
            return Vec::new();
        }
        let all_rels = || files.iter().map(|f| f.rel_path.clone()).collect::<Vec<_>>();
        if self.verify().is_err() {
            return all_rels();
        }
        let payload = json!({
            "mode": "restore",
            "root": canonical_root,
            "max_bytes": MAX_REMOTE_BYTES,
            "files": files
                .iter()
                .map(|f| json!({
                    "rel": f.rel_path,
                    "expected_b64": base64_encode(f.after.as_bytes()),
                    "target_b64": base64_encode(f.before.as_bytes()),
                }))
                .collect::<Vec<_>>(),
        });
        let Ok(stdin) = serde_json::to_vec(&payload) else {
            return all_rels();
        };
        let argv = ["python3", "-c", REMOTE_WORKSPACE_EDIT_PYTHON];
        let Ok(out) = self.client.exec_argv(
            Some(&self.machine),
            &argv,
            None,
            &BTreeMap::new(),
            Some(&stdin),
            FS_TIMEOUT,
        ) else {
            return all_rels();
        };
        if out.timed_out || out.code != Some(0) {
            return all_rels();
        }
        let Ok(reply) = serde_json::from_slice::<Value>(&out.stdout) else {
            return all_rels();
        };
        if reply.get("ok").and_then(Value::as_bool) == Some(true) {
            return Vec::new();
        }
        reply
            .get("left_changed")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>())
            .unwrap_or_else(all_rels)
    }
}

/// POSIX probe script that resolves the host's login `PATH`, checks candidate
/// formatter binaries (`<worktree>/node_modules/.bin` first when requested),
/// and walks from `dirname($1)` up to `$2` collecting config-file existence
/// and 64 KiB heads (including `.editorconfig`, `package.json`, `pyproject.toml`).
const PROBE_FORMAT_ENV_SCRIPT: &str = r#"
file="$1"
wt="${2%/}"
[ -n "$wt" ] || wt="/"
extra="$3"
exist_names="$4"
read_names="$5"
bin_specs="$6"

b64_str() {
  printf '%s' "$1" | base64 | tr -d '\r\n'
}

cur="$PATH"
login=$("${SHELL:-/bin/sh}" -l -c 'printf "__TEMPEST_FMT_PATH__=%s\n" "$PATH"' </dev/null 2>/dev/null | sed -n 's/^__TEMPEST_FMT_PATH__=//p' | tail -n 1)
merged=""
for seg in "$extra" "$login" "$cur"; do
  [ -n "$seg" ] || continue
  old_ifs="$IFS"
  IFS=':'
  for d in $seg; do
    [ -n "$d" ] || continue
    case ":$merged:" in
      *":$d:"*) ;;
      *) merged="${merged:+$merged:}$d" ;;
    esac
  done
  IFS="$old_ifs"
done
printf 'P\t%s\n' "$(b64_str "$merged")"

PATH="$merged"
export PATH

# Resolve candidate formatter binaries
if [ -n "$bin_specs" ]; then
  printf '%s\n' "$bin_specs" | while IFS=':' read -r bin proj; do
    [ -n "$bin" ] || continue
    found=""
    if [ "$proj" = "1" ] && [ -n "$wt" ] && [ -f "$wt/node_modules/.bin/$bin" ] && [ -x "$wt/node_modules/.bin/$bin" ]; then
      found="$wt/node_modules/.bin/$bin"
    else
      old_ifs="$IFS"
      IFS=':'
      for d in $PATH; do
        [ -n "$d" ] || continue
        if [ -f "$d/$bin" ] && [ -x "$d/$bin" ]; then
          found="$d/$bin"
          break
        fi
      done
      IFS="$old_ifs"
    fi
    if [ -n "$found" ]; then
      printf 'B\t%s\t%s\n' "$(b64_str "$bin")" "$(b64_str "$found")"
    fi
  done
fi

# Walk ancestor directories from dirname(file) up to wt (inclusive)
dir=$(dirname -- "$file")
while :; do
  if [ -n "$exist_names" ]; then
    printf '%s\n' "$exist_names" | while IFS= read -r name; do
      [ -n "$name" ] || continue
      cand="$dir/$name"
      if [ -f "$cand" ]; then
        printf 'F\t%s\n' "$(b64_str "$cand")"
      fi
    done
  fi
  if [ -n "$read_names" ]; then
    printf '%s\n' "$read_names" | while IFS= read -r name; do
      [ -n "$name" ] || continue
      cand="$dir/$name"
      if [ -f "$cand" ] && [ -r "$cand" ]; then
        head_b64=$(dd if="$cand" bs=65536 count=1 2>/dev/null | base64 | tr -d '\r\n')
        printf 'R\t%s\t%s\n' "$(b64_str "$cand")" "$head_b64"
      fi
    done
  fi
  if [ "$dir" = "$wt" ] || [ "$dir" = "/" ] || [ -z "$dir" ]; then
    break
  fi
  parent=$(dirname -- "$dir")
  if [ "$parent" = "$dir" ]; then
    break
  fi
  dir="$parent"
done
"#;

const CANONICALIZE_ONE_SCRIPT: &str = r#"
target="$1"
if command -v python3 >/dev/null 2>&1; then
  exec python3 -c 'import os, sys; print(os.path.realpath(sys.argv[1]))' "$target"
fi
if [ -d "$target" ]; then
  (cd -- "$target" 2>/dev/null && pwd -P) && exit 0
fi
dir=$(dirname -- "$target")
base=$(basename -- "$target")
if [ -d "$dir" ]; then
  real_dir=$(cd -- "$dir" 2>/dev/null && pwd -P) || exit 1
  if [ "$real_dir" = "/" ]; then
    printf '/%s\n' "$base"
  else
    printf '%s/%s\n' "$real_dir" "$base"
  fi
  exit 0
fi
exit 1
"#;

const CANONICALIZE_MANY_SCRIPT: &str = r#"
if command -v python3 >/dev/null 2>&1; then
  exec python3 -c '
import base64, os, sys
for p in sys.argv[1:]:
    if os.path.exists(p):
        real = os.path.realpath(p).encode("utf-8")
        print("OK:" + base64.b64encode(real).decode("ascii"))
    else:
        print("MISSING")
' "$@"
fi
b64_str() {
  printf '%s' "$1" | base64 | tr -d '\r\n'
}
for p in "$@"; do
  if [ -d "$p" ]; then
    real=$(cd -- "$p" 2>/dev/null && pwd -P) && printf 'OK:%s\n' "$(b64_str "$real")" || printf 'MISSING\n'
  elif [ -e "$p" ]; then
    dir=$(dirname -- "$p")
    base=$(basename -- "$p")
    real_dir=$(cd -- "$dir" 2>/dev/null && pwd -P) || { printf 'MISSING\n'; continue; }
    if [ "$real_dir" = "/" ]; then
      printf 'OK:%s\n' "$(b64_str "/$base")"
    else
      printf 'OK:%s\n' "$(b64_str "$real_dir/$base")"
    fi
  else
    printf 'MISSING\n'
  fi
done
"#;

/// Single-RPC descriptor-guarded (`O_DIRECTORY | O_NOFOLLOW`) remote workspace
/// edit applier and restorer. Reads a JSON request from stdin and writes a JSON
/// result to stdout.
const REMOTE_WORKSPACE_EDIT_PYTHON: &str = r#"
import base64, errno, json, os, stat, sys, uuid

O_DIR = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0) | getattr(os, "O_CLOEXEC", 0)
O_NOF = getattr(os, "O_NOFOLLOW", 0)
O_NB = getattr(os, "O_NONBLOCK", 0)
O_CLO = getattr(os, "O_CLOEXEC", 0)

def reply(obj):
    sys.stdout.write(json.dumps(obj))
    sys.stdout.flush()
    sys.exit(0)

def leaf_name(rel):
    return rel.rsplit("/", 1)[-1]

def read_all(fd, max_bytes):
    chunks = []
    total = 0
    while True:
        chunk = os.read(fd, 65536)
        if not chunk:
            return b"".join(chunks)
        total += len(chunk)
        if total > max_bytes:
            raise ValueError("too large")
        chunks.append(chunk)

def open_parent_dir(root_fd, rel):
    if not rel or "\x00" in rel:
        raise PermissionError("invalid path")
    parts = rel.split("/")
    if any(p in ("", ".", "..") for p in parts):
        raise PermissionError("path escapes the worktree")
    cur = os.dup(root_fd)
    try:
        for part in parts[:-1]:
            try:
                nxt = os.open(part, O_DIR | O_NOF, dir_fd=cur)
            except OSError as e:
                if e.errno == errno.ENOTDIR:
                    try:
                        if stat.S_ISLNK(os.lstat(part, dir_fd=cur).st_mode):
                            raise OSError(errno.ELOOP, "symbolic link")
                    except OSError as le:
                        if le.errno == errno.ELOOP:
                            raise
                raise
            os.close(cur)
            cur = nxt
        return cur, parts[-1]
    except Exception:
        os.close(cur)
        raise

def atomic_replace_checked(dir_fd, leaf, expected, target, mode, max_bytes):
    tmp = f".tempest-edit-{os.getpid()}-{uuid.uuid4().hex[:12]}"
    tfd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL | O_NOF | O_CLO, 0o600, dir_fd=dir_fd)
    try:
        view = memoryview(target)
        written = 0
        while written < len(target):
            n = os.write(tfd, view[written:])
            if n <= 0:
                raise OSError(errno.EIO, "short write")
            written += n
        os.fchmod(tfd, mode)
        os.fsync(tfd)
    except Exception:
        try:
            os.close(tfd)
        except Exception:
            pass
        try:
            os.unlink(tmp, dir_fd=dir_fd)
        except Exception:
            pass
        raise
    os.close(tfd)
    try:
        rfd = os.open(leaf, os.O_RDONLY | O_NOF | O_NB | O_CLO, dir_fd=dir_fd)
        try:
            st = os.fstat(rfd)
            if not stat.S_ISREG(st.st_mode):
                raise OSError(errno.EINVAL, "not a regular file")
            current = read_all(rfd, max_bytes)
        finally:
            os.close(rfd)
        if current != expected:
            raise FileExistsError("changed on disk")
        os.replace(tmp, leaf, src_dir_fd=dir_fd, dst_dir_fd=dir_fd)
    except Exception:
        try:
            os.unlink(tmp, dir_fd=dir_fd)
        except Exception:
            pass
        raise

def describe_err(rel, e):
    name = leaf_name(rel)
    if isinstance(e, FileExistsError):
        return f"{name} was changed on disk meanwhile"
    if isinstance(e, OSError):
        if e.errno == errno.ENOENT:
            return f"{name} is not there any more"
        if e.errno in (errno.EACCES, errno.EPERM):
            return f"{name} could not be written: Permission denied"
        if e.errno == errno.ELOOP:
            return f"{name} leads through a symbolic link"
        return f"{name} could not be written: {e.strerror or e}"
    return f"{name} could not be written: {e}"

req = json.loads(sys.stdin.read())
mode = req.get("mode")
root = req.get("root") or ""
max_bytes = int(req.get("max_bytes") or (8 * 1024 * 1024))
files = req.get("files") or []

try:
    root_fd = os.open(root, O_DIR | O_NOF)
except OSError as e:
    if mode == "restore":
        reply({"ok": False, "left_changed": [f["rel"] for f in files]})
    reply({"ok": False, "why": f"the remote worktree's folder is not there: {e.strerror or e}", "left_changed": []})

if mode == "restore":
    left_changed = []
    try:
        for item in files:
            rel = item["rel"]
            expected = base64.b64decode(item["expected_b64"])
            target = base64.b64decode(item["target_b64"])
            dir_fd = None
            try:
                dir_fd, leaf = open_parent_dir(root_fd, rel)
                rfd = os.open(leaf, os.O_RDONLY | O_NOF | O_NB | O_CLO, dir_fd=dir_fd)
                try:
                    st = os.fstat(rfd)
                    if not stat.S_ISREG(st.st_mode):
                        raise OSError(errno.EINVAL, "not a regular file")
                    cur_mode = st.st_mode & 0o7777
                    current = read_all(rfd, max_bytes)
                finally:
                    os.close(rfd)
                if current != expected:
                    raise FileExistsError("changed")
                atomic_replace_checked(dir_fd, leaf, expected, target, cur_mode, max_bytes)
            except Exception:
                left_changed.append(rel)
            finally:
                if dir_fd is not None:
                    os.close(dir_fd)
    finally:
        os.close(root_fd)
    reply({"ok": len(left_changed) == 0, "left_changed": left_changed})

# mode == "apply"
dir_fds = {}
prepared = []
seen = set()
try:
    for item in files:
        rel = item["rel"]
        if rel in seen:
            reply({"ok": False, "why": f"duplicate target {rel}", "left_changed": []})
        seen.add(rel)
        expected = base64.b64decode(item["expected_b64"])
        target = base64.b64decode(item["target_b64"])
        parent_key = rel.rsplit("/", 1)[0] if "/" in rel else ""
        try:
            if parent_key in dir_fds:
                dir_fd = dir_fds[parent_key]
                leaf = leaf_name(rel)
            else:
                dir_fd, leaf = open_parent_dir(root_fd, rel)
                dir_fds[parent_key] = dir_fd
            fd = os.open(leaf, os.O_RDWR | O_NOF | O_NB | O_CLO, dir_fd=dir_fd)
            try:
                st = os.fstat(fd)
                if not stat.S_ISREG(st.st_mode):
                    raise OSError(errno.EINVAL, "not a regular file")
                if st.st_size > max_bytes:
                    raise ValueError("too large")
                current = read_all(fd, max_bytes)
                cur_mode = st.st_mode & 0o7777
            finally:
                os.close(fd)
            if current != expected:
                raise FileExistsError("changed on disk")
            prepared.append((rel, dir_fd, leaf, expected, target, cur_mode))
        except Exception as e:
            reply({"ok": False, "why": describe_err(rel, e), "left_changed": []})

    written = []
    for entry in prepared:
        rel, dir_fd, leaf, expected, target, cur_mode = entry
        try:
            atomic_replace_checked(dir_fd, leaf, expected, target, cur_mode, max_bytes)
            written.append(entry)
        except Exception as e:
            why = describe_err(rel, e)
            left_changed = []
            for w_rel, w_dir_fd, w_leaf, w_expected, w_target, w_mode in reversed(written):
                try:
                    atomic_replace_checked(w_dir_fd, w_leaf, w_target, w_expected, w_mode, max_bytes)
                except Exception:
                    left_changed.append(w_rel)
            left_changed.reverse()
            reply({"ok": False, "why": why, "left_changed": left_changed})

    reply({"ok": True})
finally:
    for fd in dir_fds.values():
        try:
            os.close(fd)
        except Exception:
            pass
    try:
        os.close(root_fd)
    except Exception:
        pass
"#;

/// Pre-probed remote host formatting environment (`.editorconfig`, config
/// files, resolved binaries, and login `PATH`). Implements
/// [`tempest_core::formatters::FormatterHost`] so all applicability rules and
/// arguments stay shared with local formatting.
pub struct RemoteFormatEnv {
    pinned: PinnedHostIdentity,
    search_path: String,
    binaries: std::collections::HashMap<String, String>,
    existing_files: HashSet<std::path::PathBuf>,
    file_heads: std::collections::HashMap<std::path::PathBuf, Vec<u8>>,
}

impl RemoteFormatEnv {
    /// Resolve `.editorconfig` settings for `remote_file` using the probed
    /// `.editorconfig` contents from the remote host.
    pub fn editorconfig(
        &self,
        remote_file: &str,
        remote_worktree: &str,
    ) -> tempest_core::editorconfig::Settings {
        tempest_core::editorconfig::resolve_with(
            std::path::Path::new(remote_file),
            Some(std::path::Path::new(remote_worktree)),
            |candidate| {
                self.file_heads
                    .get(candidate)
                    .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            },
        )
    }
}

impl tempest_core::formatters::FormatterHost for RemoteFormatEnv {
    fn find_binary(
        &self,
        binary: &str,
        _worktree: Option<&str>,
        _prefer_project: bool,
    ) -> Option<String> {
        self.binaries.get(binary).cloned()
    }

    fn is_file(&self, path: &std::path::Path) -> bool {
        self.existing_files.contains(path) || self.file_heads.contains_key(path)
    }

    fn read_head(&self, path: &std::path::Path, max_bytes: usize) -> Option<Vec<u8>> {
        self.file_heads.get(path).map(|bytes| bytes[..bytes.len().min(max_bytes)].to_vec())
    }

    fn run_formatter(
        &self,
        binary: &str,
        args: &[String],
        cwd: Option<&str>,
        input: &[u8],
        timeout: Duration,
    ) -> Result<tempest_core::formatters::FormatterExecResult, String> {
        self.pinned.verify()?;
        let mut argv: Vec<&str> = Vec::with_capacity(1 + args.len());
        argv.push(binary);
        for arg in args {
            argv.push(arg.as_str());
        }
        let mut env = BTreeMap::new();
        if !self.search_path.is_empty() {
            env.insert("PATH".to_owned(), self.search_path.clone());
        }
        let output = self
            .pinned
            .client
            .exec_argv(Some(&self.pinned.machine), &argv, cwd, &env, Some(input), timeout)
            .map_err(|err| hc_error(&self.pinned.machine, err))?;
        Ok(tempest_core::formatters::FormatterExecResult {
            code: output.code,
            stdout: output.stdout,
            stderr: output.stderr,
            timed_out: output.timed_out,
            truncated: output.truncated,
        })
    }
}

/// Runs Git commands and working-tree file access for a folder on an SSH host.
/// Verifies that the host folder is itself the Git repository root so
/// repository-relative paths reported by Git always match the folder.
#[cfg(test)]
type TestRestoreHook = Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>;
#[cfg(test)]
type TestWireObserver = Arc<Mutex<Option<Arc<dyn Fn(&[u8]) + Send + Sync>>>>;

#[derive(Clone)]
pub struct RemoteGit {
    client: Arc<RwLock<HcClient>>,
    machine: String,
    worktree: String,
    verified_root: Arc<Mutex<bool>>,
    #[cfg(test)]
    before_remote_restore_hook: TestRestoreHook,
    #[cfg(test)]
    before_remote_discard_hook: TestRestoreHook,
    #[cfg(test)]
    before_remote_discard_apply_hook: TestRestoreHook,
    #[cfg(test)]
    before_remote_preview_hash_hook: TestRestoreHook,
    #[cfg(test)]
    restore_wire_observer: TestWireObserver,
}

impl RemoteGit {
    pub fn new(client: HcClient, machine: impl Into<String>, worktree: impl Into<String>) -> Self {
        Self {
            client: Arc::new(RwLock::new(client.posix_only())),
            machine: machine.into(),
            worktree: worktree.into(),
            verified_root: Arc::new(Mutex::new(false)),
            #[cfg(test)]
            before_remote_restore_hook: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            before_remote_discard_hook: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            before_remote_discard_apply_hook: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            before_remote_preview_hash_hook: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            restore_wire_observer: Arc::new(Mutex::new(None)),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_before_remote_restore_hook(&self, hook: impl Fn() + Send + Sync + 'static) {
        *self.before_remote_restore_hook.lock() = Some(Arc::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn set_before_remote_discard_hook(&self, hook: impl Fn() + Send + Sync + 'static) {
        *self.before_remote_discard_hook.lock() = Some(Arc::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn set_before_remote_discard_apply_hook(
        &self,
        hook: impl Fn() + Send + Sync + 'static,
    ) {
        *self.before_remote_discard_apply_hook.lock() = Some(Arc::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn set_before_remote_preview_hash_hook(
        &self,
        hook: impl Fn() + Send + Sync + 'static,
    ) {
        *self.before_remote_preview_hash_hook.lock() = Some(Arc::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn clear_test_hooks(&self) {
        *self.before_remote_restore_hook.lock() = None;
        *self.before_remote_discard_hook.lock() = None;
        *self.before_remote_discard_apply_hook.lock() = None;
        *self.before_remote_preview_hash_hook.lock() = None;
    }

    #[cfg(test)]
    pub(crate) fn set_restore_wire_observer(
        &self,
        observer: impl Fn(&[u8]) + Send + Sync + 'static,
    ) {
        *self.restore_wire_observer.lock() = Some(Arc::new(observer));
    }

    /// Swap in a freshly connected client after local herdr-core restarts.
    pub fn rebind_client(&self, client: HcClient) {
        *self.client.write() = client.posix_only();
        *self.verified_root.lock() = false;
    }

    pub(crate) fn client(&self) -> HcClient {
        self.client.read().clone()
    }

    pub(crate) fn machine(&self) -> &str {
        &self.machine
    }

    pub(crate) fn worktree(&self) -> &str {
        &self.worktree
    }

    fn safe_relative<'a>(&self, relative: &'a str) -> Option<&'a str> {
        if relative.is_empty()
            || relative.starts_with('/')
            || relative.ends_with('/')
            || relative.split('/').any(|part| part.is_empty() || part == "..")
        {
            return None;
        }
        Some(relative)
    }

    /// Confirm that `self.worktree` is the repository's top-level directory
    /// (comparing physical paths), so repo-root paths from `git status` can
    /// never point at the wrong file inside a subdirectory.
    fn ensure_repo_root(&self) -> Result<(), VcsError> {
        if *self.verified_root.lock() {
            return Ok(());
        }
        let out = self
            .client()
            .exec_argv(
                Some(&self.machine),
                &["/bin/sh", "-c", GIT_TOPLEVEL_SCRIPT, "_", &self.worktree],
                None,
                &BTreeMap::new(),
                None,
                FS_TIMEOUT,
            )
            .map_err(|error| VcsError::new(hc_error(&self.machine, error)))?;
        if out.timed_out {
            return Err(VcsError::new(format!(
                "Checking Git repository root timed out on {}",
                self.machine
            )));
        }
        if !out.succeeded() {
            let reason = stderr_reason(&out.stderr);
            return Err(VcsError::new(if reason.is_empty() {
                "Not a Git repository".to_owned()
            } else {
                reason
            }));
        }
        let mut parts = out.stdout.split(|&byte| byte == 0);
        let phys = parts.next().and_then(|s| std::str::from_utf8(s).ok()).unwrap_or_default();
        let top = parts.next().and_then(|s| std::str::from_utf8(s).ok()).unwrap_or_default();
        let phys = phys.trim_end_matches('/');
        let top = top.trim_end_matches('/');
        if phys.is_empty() || top.is_empty() || phys != top {
            return Err(VcsError::new(format!(
                "This folder is inside a Git repository rooted at {}. Add the repository root folder to use Git here.",
                shown_path(top)
            )));
        }
        *self.verified_root.lock() = true;
        Ok(())
    }

    fn run_git_raw_inner(
        &self,
        args: &[&str],
        stdin: Option<&[u8]>,
        max_stdout_bytes: Option<u64>,
    ) -> Result<(i32, Vec<u8>, String), VcsError> {
        self.ensure_repo_root()?;
        let mut argv = Vec::with_capacity(args.len() + 1);
        argv.push("git");
        argv.extend_from_slice(args);
        let out = self
            .client()
            .exec_argv(
                Some(&self.machine),
                &argv,
                Some(&self.worktree),
                &agent_env(&self.machine),
                stdin,
                GIT_TIMEOUT,
            )
            .map_err(|error| VcsError::new(hc_error(&self.machine, error)))?;
        if out.timed_out {
            return Err(VcsError::new(format!(
                "{} timed out on {}",
                tempest_core::redact::without_secrets_in_command("git", args),
                self.machine
            )));
        }
        if out.truncated {
            return Err(VcsError::new(format!(
                "{} output was truncated (over 8 MB) on {}",
                tempest_core::redact::without_secrets_in_command("git", args),
                self.machine
            )));
        }
        if let Some(limit) = max_stdout_bytes
            && out.stdout.len() as u64 > limit
        {
            return Err(VcsError::new(format!(
                "Diff is too large to display (exceeds {} MB).",
                (limit / (1024 * 1024)).max(1)
            )));
        }
        Ok((out.code.unwrap_or(-1), out.stdout, String::from_utf8_lossy(&out.stderr).into_owned()))
    }

    fn run_git_inner(&self, args: &[&str], stdin: Option<&[u8]>) -> Result<vcs::Output, VcsError> {
        let (code, stdout, stderr) = self.run_git_raw_inner(args, stdin, None)?;
        Ok(vcs::Output { code, stdout: String::from_utf8_lossy(&stdout).into_owned(), stderr })
    }

    /// Two-phase single-session remote discard:
    /// 1. Starts an ephemeral `REMOTE_HANDSHAKE_DISCARD_PYTHON` helper and binds
    ///    to its verified `core.id` (rejecting alias reassignment since diff load).
    /// 2. Reads the live diff/untracked file from THAT exact bound core, checks
    ///    `req.expected_fingerprint`, builds the exact discard patch, stamps
    ///    `# Machine-Id: <core.id>`, and saves/fsyncs the backup durably on the
    ///    Mac BEFORE sending any destructive request.
    /// 3. Sends `APPLY:<b64_patch>\n` over THAT SAME ALREADY-OPEN BOUND CHANNEL
    ///    so even a mid-discard SSH alias reassignment cannot stamp B's ID on
    ///    A's patch or send A's patch bytes to B.
    fn discard_hunk_atomic_inner(
        &self,
        req: &HunkActionRequest<'_>,
        expected_machine_id: Option<&str>,
    ) -> Result<HunkActionResult, HunkActionError> {
        let Some(expected_id) = expected_machine_id.filter(|s| !s.is_empty()) else {
            return Err(HunkActionError::vcs(
                "Missing verified SSH host identity for this diff; refresh and try again.",
            ));
        };
        let Some(backup_dir) = req.backup_dir else {
            return Err(HunkActionError::vcs(
                "Cannot discard without a backup directory configured.",
            ));
        };
        validate_relative_path(req.path).map_err(HunkActionError::Vcs)?;
        if let Some(old) = req.old_path {
            validate_relative_path(old).map_err(HunkActionError::Vcs)?;
        }

        #[cfg(test)]
        if let Some(hook) = self.before_remote_discard_hook.lock().clone() {
            hook();
        }

        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let client = self.client();
        let helper = client
            .run_ephemeral(RunParams {
                argv: vec![
                    "python3".to_owned(),
                    "-c".to_owned(),
                    REMOTE_HANDSHAKE_DISCARD_PYTHON.to_owned(),
                    nonce.clone(),
                ],
                cwd: None,
                env: BTreeMap::new(),
                labels: BTreeMap::from([("tempest.discard-helper".to_owned(), nonce.clone())]),
                cols: 200,
                rows: 24,
                on: Some(self.machine.clone()),
            })
            .map_err(|error| HunkActionError::vcs(hc_error(&self.machine, error)))?;

        let (sink, events) = DiscardHelperSink::new();
        let (stream, bound_helper) = client
            .attach_checked(&helper.address, 200, 24, 50, true, Box::new(sink))
            .map_err(|error| HunkActionError::vcs(hc_error(&self.machine, error)))?;
        if bound_helper.labels.get("tempest.discard-helper").map(String::as_str)
            != Some(nonce.as_str())
        {
            stream.detach();
            return Err(HunkActionError::vcs(format!(
                "SSH host target for {} changed; discard refused.",
                self.machine
            )));
        }

        let ready_deadline = Instant::now() + Duration::from_secs(10);
        let core_id = loop {
            let Some(rem) = ready_deadline.checked_duration_since(Instant::now()) else {
                let _ = stream.write_checked(b"ABORT\n");
                stream.detach();
                return Err(HunkActionError::vcs(format!(
                    "Timed out verifying remote host {} before discard.",
                    self.machine
                )));
            };
            match events.recv_timeout(rem) {
                Ok(DiscardHelperEvent::Ready { core_id, nonce: got_nonce }) => {
                    if got_nonce != nonce || core_id.is_empty() {
                        let _ = stream.write_checked(b"ABORT\n");
                        stream.detach();
                        return Err(HunkActionError::vcs(format!(
                            "Could not verify remote host identity for {}; discard refused.",
                            self.machine
                        )));
                    }
                    break core_id;
                }
                Ok(DiscardHelperEvent::AckErr { message })
                | Ok(DiscardHelperEvent::ReadErr { message }) => {
                    stream.detach();
                    return Err(HunkActionError::vcs(if message.is_empty() {
                        format!("Remote discard helper failed on {}.", self.machine)
                    } else {
                        message
                    }));
                }
                Ok(DiscardHelperEvent::Closed) | Err(_) => {
                    let _ = stream.write_checked(b"ABORT\n");
                    stream.detach();
                    return Err(HunkActionError::vcs(format!(
                        "Remote host {} closed before verifying identity.",
                        self.machine
                    )));
                }
                Ok(DiscardHelperEvent::ReadOk { .. })
                | Ok(DiscardHelperEvent::AckOk)
                | Ok(DiscardHelperEvent::HashReady) => {}
            }
        };

        if core_id != expected_id {
            let _ = stream.write_checked(b"ABORT\n");
            stream.detach();
            return Err(HunkActionError::vcs(format!(
                "SSH host target for {} changed since this diff was loaded; discard refused.",
                self.machine
            )));
        }

        // Phase 1: read live diff / untracked file strictly from this bound core.
        let read_req = json!({
            "worktree": self.worktree,
            "path": req.path,
            "untracked": req.untracked,
            "max_bytes": MAX_PATCH_BYTES,
        })
        .to_string();
        let read_line = format!("READ:{}\n", base64_encode(read_req.as_bytes()));
        if let Err(err) = stream.write_checked(read_line.as_bytes()) {
            stream.detach();
            return Err(HunkActionError::vcs(hc_error(&self.machine, err)));
        }

        let read_deadline = Instant::now() + GIT_TIMEOUT;
        let read_b64 = loop {
            let Some(rem) = read_deadline.checked_duration_since(Instant::now()) else {
                let _ = stream.write_checked(b"ABORT\n");
                stream.detach();
                return Err(HunkActionError::vcs(format!(
                    "Timed out reading live diff on {} before discard.",
                    self.machine
                )));
            };
            match events.recv_timeout(rem) {
                Ok(DiscardHelperEvent::ReadOk { payload_b64 }) => break payload_b64,
                Ok(DiscardHelperEvent::ReadErr { message })
                | Ok(DiscardHelperEvent::AckErr { message }) => {
                    stream.detach();
                    return Err(HunkActionError::vcs(if message.is_empty() {
                        format!("Could not read live diff on {}.", self.machine)
                    } else {
                        message
                    }));
                }
                Ok(DiscardHelperEvent::Closed) | Err(_) => {
                    stream.detach();
                    return Err(HunkActionError::vcs(format!(
                        "Connection to {} closed before reading live diff.",
                        self.machine
                    )));
                }
                Ok(DiscardHelperEvent::Ready { .. })
                | Ok(DiscardHelperEvent::AckOk)
                | Ok(DiscardHelperEvent::HashReady) => {}
            }
        };

        let resp_bytes = base64_decode(&read_b64).ok_or_else(|| {
            let _ = stream.write_checked(b"ABORT\n");
            stream.detach();
            HunkActionError::vcs("Malformed remote diff response.")
        })?;
        let resp: Value = serde_json::from_slice(&resp_bytes).map_err(|_| {
            let _ = stream.write_checked(b"ABORT\n");
            stream.detach();
            HunkActionError::vcs("Malformed remote diff JSON.")
        })?;

        let live = if req.untracked {
            let status_z = base64_decode(resp["status_z_b64"].as_str().unwrap_or_default())
                .unwrap_or_default();
            let still_untracked = parse_status_z_bytes(&status_z)
                .files
                .iter()
                .any(|f| f.path == req.path && f.change_type == ChangeType::Untracked && !f.staged);
            let found = resp["found"].as_bool().unwrap_or(false);
            if !still_untracked || !found {
                parse_file_patch_bytes(b"", req.path)
            } else {
                let bytes = base64_decode(resp["bytes_b64"].as_str().unwrap_or_default())
                    .unwrap_or_default();
                let mode = resp["mode"].as_u64().map(|m| (m as u32) & 0o777);
                let gid = resp["gid"].as_u64().map(|g| g as u32);
                let executable = mode.is_some_and(|m| m & 0o100 != 0);
                let git_mode = if executable { "100755" } else { "100644" };
                let attr_z = base64_decode(resp["attr_z_b64"].as_str().unwrap_or_default())
                    .unwrap_or_default();
                let attrs = parse_untracked_options_from_raw(
                    &attr_z,
                    resp["raw_hash"].as_str().unwrap_or_default(),
                    resp["clean_hash"].as_str().unwrap_or_default(),
                    resp["lf_hash"].as_str().unwrap_or_default(),
                );
                build_untracked_file_patch_with_unix_mode(req.path, &bytes, git_mode, mode, &attrs)
                    .map(|mut parsed| {
                        parsed.untracked_unix_gid = gid;
                        parsed
                    })
            }
        } else {
            let diff_bytes =
                base64_decode(resp["diff_b64"].as_str().unwrap_or_default()).unwrap_or_default();
            parse_file_patch_bytes(&diff_bytes, req.path)
        }
        .map_err(|err| {
            let _ = stream.write_checked(b"ABORT\n");
            stream.detach();
            HunkActionError::Vcs(err)
        })?;

        if live.fingerprint != req.expected_fingerprint {
            let _ = stream.write_checked(b"ABORT\n");
            stream.detach();
            return Err(HunkActionError::StaleDiff);
        }

        let built =
            match build_patch(&live, req.hunk_index, req.selected_lines, HunkAction::Discard) {
                Ok(built) => built,
                Err(err) => {
                    let _ = stream.write_checked(b"ABORT\n");
                    stream.detach();
                    return Err(err);
                }
            };
        if built.bytes.len() > MAX_REMOTE_BYTES {
            let _ = stream.write_checked(b"ABORT\n");
            stream.detach();
            return Err(HunkActionError::vcs(
                "Patch exceeds the 8 MB limit for remote SSH host operations.",
            ));
        }

        #[cfg(test)]
        if let Some(hook) = self.before_remote_discard_apply_hook.lock().clone() {
            hook();
        }

        // Stamp `# Machine-Id:` from THIS bound core's verified `core_id`
        // (matching SSH `target` ONLY if the live machine entry still has this
        // exact `core_id`), and make the local backup durable BEFORE Phase 2.
        let matching_ssh_target = client.machines().ok().and_then(|list| {
            list.into_iter().find(|m| {
                m.id == core_id
                    && m.name == self.machine
                    && m.is_connected()
                    && !m.via
                    && !m.target.is_empty()
            })
        });
        let target = match matching_ssh_target {
            Some(m) => RestoreTarget::Ssh {
                target: m.target,
                remote_root: self.worktree.clone(),
                machine_id: Some(core_id.clone()),
            },
            None => RestoreTarget::HerdrMachine {
                machine: self.machine.clone(),
                remote_root: self.worktree.clone(),
                machine_id: Some(core_id.clone()),
            },
        };
        let original_mode =
            if built.removes_whole_untracked_file { live.untracked_unix_mode } else { None };
        let original_gid = if original_mode.is_some_and(group_bits_affect_access) {
            live.untracked_unix_gid
        } else {
            None
        };
        let patch_sha256 = compute_discard_backup_digest(
            req.worktree_label,
            Some(&core_id),
            original_mode,
            original_gid,
            &built.bytes,
        );
        let backup_path = match save_discard_backup_with_options(
            backup_dir,
            req.worktree_label,
            req.path,
            &built.bytes,
            DiscardBackupOptions {
                restore_target: Some(&target),
                added: built.added,
                removed: built.removed,
                original_mode,
                original_gid,
            },
        ) {
            Ok(path) => path,
            Err(err) => {
                let _ = stream.write_checked(b"ABORT\n");
                stream.detach();
                return Err(HunkActionError::Vcs(err));
            }
        };

        // Phase 2: apply `--reverse` over THAT SAME ALREADY-OPEN BOUND CHANNEL!
        let apply_line = format!("APPLY:{}\n", base64_encode(&built.bytes));
        for chunk in apply_line.as_bytes().chunks(4096) {
            if let Err(err) = stream.write_checked(chunk) {
                stream.detach();
                return Err(HunkActionError::vcs(format!(
                    "{} (backup kept at {})",
                    hc_error(&self.machine, err),
                    backup_path.display()
                )));
            }
        }

        let apply_deadline = Instant::now() + GIT_TIMEOUT;
        let applied = loop {
            let Some(rem) = apply_deadline.checked_duration_since(Instant::now()) else {
                let _ = stream.write_checked(b"ABORT\n");
                break Err(format!("Timed out discarding changes on {}.", self.machine));
            };
            match events.recv_timeout(rem) {
                Ok(DiscardHelperEvent::AckOk) => break Ok(()),
                Ok(DiscardHelperEvent::AckErr { message })
                | Ok(DiscardHelperEvent::ReadErr { message }) => {
                    break Err(if message.is_empty() {
                        format!("Could not discard changes on {}.", self.machine)
                    } else {
                        message
                    });
                }
                Ok(DiscardHelperEvent::Closed) | Err(_) => {
                    break Err(format!(
                        "Connection to {} closed before confirming discard.",
                        self.machine
                    ));
                }
                Ok(DiscardHelperEvent::Ready { .. })
                | Ok(DiscardHelperEvent::ReadOk { .. })
                | Ok(DiscardHelperEvent::HashReady) => {}
            }
        };
        stream.detach();
        if let Err(err) = applied {
            return Err(HunkActionError::vcs(format!(
                "{err} (backup kept at {})",
                backup_path.display()
            )));
        }

        prune_discard_backups(backup_dir, &backup_path);
        Ok(HunkActionResult {
            backup_path: Some(backup_path),
            patch_sha256: Some(patch_sha256),
            added: built.added,
            removed: built.removed,
        })
    }

    /// Load a single file's diff or untracked preview inside ONE identity-bound
    /// remote helper session so raw working-tree bytes, `git status`,
    /// `git check-attr`, and CRLF `git hash-object` all run on the SAME verified
    /// core without ever re-transmitting file bytes over a mutable SSH alias.
    /// Stamps `ParsedFilePatch.source_machine_id` directly from that session's
    /// `hello.core.id`.
    fn read_file_patch_bound_inner(
        &self,
        file_path: &str,
        old_path: Option<&str>,
        staged: bool,
        untracked: bool,
    ) -> Result<tempest_core::vcs::git_patch::ParsedFilePatch, VcsError> {
        use tempest_core::vcs::git_changes::parse_status_z_bytes;
        use tempest_core::vcs::git_patch::{
            MAX_PATCH_BYTES, build_untracked_file_patch_with_unix_mode, parse_file_patch_bytes,
        };

        // Pre-flight check that the alias currently resolves to a connected
        // machine with a permanent identity; the actual `source_machine_id` is
        // stamped strictly from the bound helper's `READY:{core_id}:{nonce};`.
        let _ = self.current_machine_id()?;
        let client = self.client();
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let helper = client
            .run_ephemeral(tempest_hc::RunParams {
                argv: vec![
                    "python3".to_owned(),
                    "-c".to_owned(),
                    REMOTE_HANDSHAKE_DISCARD_PYTHON.to_owned(),
                    nonce.clone(),
                ],
                cwd: None,
                env: BTreeMap::new(),
                labels: BTreeMap::from([("tempest.preview-helper".to_owned(), nonce.clone())]),
                cols: 200,
                rows: 24,
                on: Some(self.machine.clone()),
            })
            .map_err(|err| VcsError::new(hc_error(&self.machine, err)))?;
        let (sink, events) = DiscardHelperSink::new();
        let (stream, bound) = client
            .attach_checked(&helper.address, 200, 24, 50, true, Box::new(sink))
            .map_err(|err| VcsError::new(hc_error(&self.machine, err)))?;
        if bound.labels.get("tempest.preview-helper").map(String::as_str) != Some(nonce.as_str()) {
            stream.detach();
            return Err(VcsError::new(format!(
                "SSH host target for {} changed during diff preview; retry.",
                self.machine
            )));
        }

        let ready_deadline = Instant::now() + Duration::from_secs(10);
        let core_id = loop {
            let Some(rem) = ready_deadline.checked_duration_since(Instant::now()) else {
                let _ = stream.write_checked(b"ABORT\n");
                stream.detach();
                return Err(VcsError::new(format!(
                    "Timed out verifying remote host {} during diff preview.",
                    self.machine
                )));
            };
            match events.recv_timeout(rem) {
                Ok(DiscardHelperEvent::Ready { core_id, nonce: got_nonce }) => {
                    if got_nonce != nonce || core_id.is_empty() {
                        let _ = stream.write_checked(b"ABORT\n");
                        stream.detach();
                        return Err(VcsError::new(format!(
                            "Could not verify SSH host identity for {}.",
                            self.machine
                        )));
                    }
                    break core_id;
                }
                Ok(DiscardHelperEvent::ReadErr { message })
                | Ok(DiscardHelperEvent::AckErr { message }) => {
                    stream.detach();
                    return Err(VcsError::new(if message.is_empty() {
                        format!("Remote diff helper failed on {}.", self.machine)
                    } else {
                        message
                    }));
                }
                Ok(DiscardHelperEvent::Closed) | Err(_) => {
                    let _ = stream.write_checked(b"ABORT\n");
                    stream.detach();
                    return Err(VcsError::new(format!(
                        "Remote host {} closed before verifying identity.",
                        self.machine
                    )));
                }
                Ok(DiscardHelperEvent::ReadOk { .. })
                | Ok(DiscardHelperEvent::AckOk)
                | Ok(DiscardHelperEvent::HashReady) => {}
            }
        };

        #[cfg(test)]
        let pause_before_hash = self.before_remote_preview_hash_hook.lock().is_some();
        #[cfg(not(test))]
        let pause_before_hash = false;

        let read_req = json!({
            "worktree": self.worktree,
            "path": file_path,
            "old_path": old_path,
            "staged": staged,
            "untracked": untracked,
            "preview_only": true,
            "pause_before_hash": pause_before_hash,
            "max_bytes": MAX_PATCH_BYTES,
        })
        .to_string();
        let read_line = format!("READ:{}\n", base64_encode(read_req.as_bytes()));
        if let Err(err) = stream.write_checked(read_line.as_bytes()) {
            stream.detach();
            return Err(VcsError::new(hc_error(&self.machine, err)));
        }

        let read_deadline = Instant::now() + GIT_TIMEOUT;
        let read_b64 = loop {
            let Some(rem) = read_deadline.checked_duration_since(Instant::now()) else {
                let _ = stream.write_checked(b"ABORT\n");
                stream.detach();
                return Err(VcsError::new(format!(
                    "Timed out reading diff preview on {}.",
                    self.machine
                )));
            };
            match events.recv_timeout(rem) {
                Ok(DiscardHelperEvent::HashReady) => {
                    #[cfg(test)]
                    if let Some(hook) = self.before_remote_preview_hash_hook.lock().clone() {
                        hook();
                    }
                    if let Err(err) = stream.write_checked(b"HASH_GO\n") {
                        stream.detach();
                        return Err(VcsError::new(hc_error(&self.machine, err)));
                    }
                }
                Ok(DiscardHelperEvent::ReadOk { payload_b64 }) => break payload_b64,
                Ok(DiscardHelperEvent::ReadErr { message })
                | Ok(DiscardHelperEvent::AckErr { message }) => {
                    stream.detach();
                    return Err(VcsError::new(if message.is_empty() {
                        format!("Could not read diff on {}.", self.machine)
                    } else {
                        message
                    }));
                }
                Ok(DiscardHelperEvent::Closed) | Err(_) => {
                    stream.detach();
                    return Err(VcsError::new(format!(
                        "Connection to {} closed before diff preview finished.",
                        self.machine
                    )));
                }
                Ok(DiscardHelperEvent::Ready { .. }) | Ok(DiscardHelperEvent::AckOk) => {}
            }
        };
        stream.detach();

        let resp_bytes = base64_decode(&read_b64)
            .ok_or_else(|| VcsError::new("Malformed remote diff response."))?;
        let resp: Value = serde_json::from_slice(&resp_bytes)
            .map_err(|_| VcsError::new("Malformed remote diff JSON."))?;

        let mut parsed = if untracked && !staged {
            let status_z = base64_decode(resp["status_z_b64"].as_str().unwrap_or_default())
                .unwrap_or_default();
            let still_untracked = parse_status_z_bytes(&status_z).files.iter().any(|f| {
                f.path == file_path && f.change_type == ChangeType::Untracked && !f.staged
            });
            let found = resp["found"].as_bool().unwrap_or(false);
            if !still_untracked || !found {
                parse_file_patch_bytes(b"", file_path)?
            } else {
                let bytes = base64_decode(resp["bytes_b64"].as_str().unwrap_or_default())
                    .unwrap_or_default();
                let mode = resp["mode"].as_u64().map(|m| (m as u32) & 0o777);
                let gid = resp["gid"].as_u64().map(|g| g as u32);
                let executable = mode.is_some_and(|m| m & 0o100 != 0);
                let git_mode = if executable { "100755" } else { "100644" };
                let attr_z = base64_decode(resp["attr_z_b64"].as_str().unwrap_or_default())
                    .unwrap_or_default();
                let attrs = parse_untracked_options_from_raw(
                    &attr_z,
                    resp["raw_hash"].as_str().unwrap_or_default(),
                    resp["clean_hash"].as_str().unwrap_or_default(),
                    resp["lf_hash"].as_str().unwrap_or_default(),
                );
                let mut p = build_untracked_file_patch_with_unix_mode(
                    file_path, &bytes, git_mode, mode, &attrs,
                )?;
                p.untracked_unix_gid = gid;
                p
            }
        } else {
            let diff_bytes =
                base64_decode(resp["diff_b64"].as_str().unwrap_or_default()).unwrap_or_default();
            parse_file_patch_bytes(&diff_bytes, file_path)?
        };
        parsed.source_machine_id = Some(core_id);
        Ok(parsed)
    }
}

impl RemoteGit {
    /// The branch checked out (none when `HEAD` is detached) and what the
    /// folder has changed since the trunk: as the sidebar counts it for a
    /// worktree here, but for what a `.gitattributes` says is generated. The
    /// changes are none when they could not be counted.
    pub fn branch_and_changes(&self) -> Result<(Option<String>, Option<vcs::DiffStats>), String> {
        let head = self
            .run_git(&["symbolic-ref", "--short", "-q", "HEAD"])
            .map_err(|error| error.to_string())?;
        // Only Git's newline: a name can end in what Rust takes for a space.
        let name = head.stdout.strip_suffix('\n').unwrap_or(&head.stdout);
        let branch = Some(name.to_owned()).filter(|b| head.code == 0 && !b.is_empty());
        let changes = || {
            // A repository without a trunk by one of the usual names: from the
            // last commit, as for a worktree here.
            let base = GitChanges::on_host(self)
                .trunk_merge_base()
                .map_or_else(|_| "HEAD".to_owned(), |(base, _)| base);
            let args = [
                "diff",
                "--numstat",
                "-z",
                "--no-ext-diff",
                "--no-relative",
                "--submodule=short",
                "-M",
                &base,
            ];
            let (code, raw, _) = self.run_git_raw_bounded(&args, MAX_REMOTE_BYTES as u64).ok()?;
            (code == 0).then(|| {
                vcs::diff_filter::parse_numstat_z(&raw, |path| {
                    !vcs::diff_filter::is_excluded_from_diff_stats(path)
                })
            })
        };
        Ok((branch, changes()))
    }
}

impl GitHost for RemoteGit {
    fn run_git(&self, args: &[&str]) -> Result<vcs::Output, VcsError> {
        self.run_git_inner(args, None)
    }

    fn run_git_raw_bounded(
        &self,
        args: &[&str],
        max_bytes: u64,
    ) -> Result<(i32, Vec<u8>, String), VcsError> {
        self.run_git_raw_inner(args, None, Some(max_bytes))
    }

    fn run_git_with_stdin(&self, args: &[&str], stdin: &[u8]) -> Result<vcs::Output, VcsError> {
        const MAX_REMOTE_PATCH_BYTES: usize = 8 * 1024 * 1024;
        if stdin.len() > MAX_REMOTE_PATCH_BYTES {
            return Err(VcsError::new(
                "Patch exceeds the 8 MB limit for remote SSH host operations.",
            ));
        }
        self.run_git_inner(args, Some(stdin))
    }

    fn read_file(&self, relative: &str) -> Option<String> {
        self.ensure_repo_root().ok()?;
        let relative = self.safe_relative(relative)?;
        let full = hosts::join_remote_path(&self.worktree, relative);
        read_text_paged(&self.client(), &self.machine, &full).ok()
    }

    fn read_working_file_checked(
        &self,
        relative: &str,
        max_bytes: u64,
    ) -> Result<ContainedFileBytes, VcsError> {
        self.ensure_repo_root()?;
        let Some(relative) = self.safe_relative(relative) else {
            return Err(VcsError::new("Path escapes the worktree."));
        };
        let cap_str = max_bytes.to_string();
        let argv =
            ["python3", "-c", CONTAINED_READ_WITH_MODE_PYTHON, &self.worktree, relative, &cap_str];
        let out = self
            .client()
            .exec_argv(Some(&self.machine), &argv, None, &BTreeMap::new(), None, FS_TIMEOUT)
            .map_err(|error| VcsError::new(hc_error(&self.machine, error)))?;
        if out.timed_out {
            return Err(VcsError::new(format!(
                "Timed out reading {} on {}.",
                shown_path(relative),
                self.machine
            )));
        }
        match out.code {
            Some(0) => {
                if out.truncated
                    || out.stdout.len() < 4
                    || (out.stdout.len() - 4) as u64 > max_bytes
                {
                    return Err(VcsError::new(format!(
                        "{} is too large to diff (exceeds {} MB).",
                        shown_path(relative),
                        (max_bytes / (1024 * 1024)).max(1)
                    )));
                }
                let mode_str = std::str::from_utf8(&out.stdout[..4])
                    .map_err(|_| VcsError::new("Malformed file mode header from remote host."))?;
                let raw_mode = u32::from_str_radix(mode_str, 8)
                    .map_err(|_| VcsError::new("Malformed octal file mode from remote host."))?
                    & 0o777;
                let executable = raw_mode & 0o100 != 0;
                Ok(ContainedFileBytes::Contents {
                    bytes: out.stdout[4..].to_vec(),
                    executable,
                    mode: Some(raw_mode),
                    gid: None,
                })
            }
            Some(2) => Ok(ContainedFileBytes::NotFound),
            Some(13) => Err(VcsError::new(format!(
                "Permission denied reading {} on {}.",
                shown_path(relative),
                self.machine
            ))),
            Some(18) => Err(VcsError::new("Refusing to read through a symbolic link.")),
            Some(21) => Err(VcsError::new("Cannot diff a non-regular file.")),
            Some(22) => Err(VcsError::new("Path escapes the worktree.")),
            Some(27) => Err(VcsError::new(format!(
                "{} is too large to diff (exceeds {} MB).",
                shown_path(relative),
                (max_bytes / (1024 * 1024)).max(1)
            ))),
            Some(127) => Err(VcsError::new(format!(
                "python3 is required on {} for safe file reads.",
                self.machine
            ))),
            _ => {
                let reason = stderr_reason(&out.stderr);
                Err(VcsError::new(if reason.is_empty() {
                    format!("Could not read {} on {}.", shown_path(relative), self.machine)
                } else {
                    reason
                }))
            }
        }
    }

    fn remove_file(&self, relative: &str) -> Result<(), VcsError> {
        self.ensure_repo_root()?;
        let Some(relative) = self.safe_relative(relative) else {
            return Err(VcsError::new("Refusing to remove a path outside the worktree."));
        };
        // Remove only a single non-directory entry strictly inside the worktree
        // without traversing any ancestor symlinks.
        let out = self
            .client()
            .exec_argv(
                Some(&self.machine),
                &["/bin/sh", "-c", CONTAINED_DELETE_SCRIPT, "_", &self.worktree, relative],
                None,
                &BTreeMap::new(),
                None,
                FS_TIMEOUT,
            )
            .map_err(|error| VcsError::new(hc_error(&self.machine, error)))?;
        if out.timed_out {
            return Err(VcsError::new(format!(
                "Timed out removing {} on {}",
                shown_path(relative),
                self.machine
            )));
        }
        match out.code {
            Some(0) | Some(2) => Ok(()),
            Some(18) => Err(VcsError::new("Refusing to remove through a symbolic link.")),
            _ => {
                let reason = stderr_reason(&out.stderr);
                Err(VcsError::new(if reason.is_empty() {
                    format!("Could not remove {}", shown_path(relative))
                } else {
                    reason
                }))
            }
        }
    }

    fn set_working_file_mode(&self, relative: &str, mode: u32) -> Result<(), VcsError> {
        self.ensure_repo_root()?;
        let Some(relative) = self.safe_relative(relative) else {
            return Err(VcsError::new("Path escapes the worktree."));
        };
        let mode_str = format!("{:04o}", mode & 0o777);
        let argv = ["python3", "-c", CONTAINED_CHMOD_PYTHON, &self.worktree, relative, &mode_str];
        let out = self
            .client()
            .exec_argv(Some(&self.machine), &argv, None, &BTreeMap::new(), None, FS_TIMEOUT)
            .map_err(|error| VcsError::new(hc_error(&self.machine, error)))?;
        if out.timed_out {
            return Err(VcsError::new(format!(
                "Timed out restoring permissions on {} on {}.",
                shown_path(relative),
                self.machine
            )));
        }
        match out.code {
            Some(0) => Ok(()),
            Some(18) => Err(VcsError::new("Refusing to chmod through a symbolic link.")),
            Some(21) => Err(VcsError::new("Refusing to chmod a non-regular file.")),
            Some(22) => Err(VcsError::new("Path escapes the worktree.")),
            Some(127) => Err(VcsError::new(format!(
                "python3 is required on {} to restore file permissions.",
                self.machine
            ))),
            _ => {
                let reason = stderr_reason(&out.stderr);
                Err(VcsError::new(if reason.is_empty() {
                    format!(
                        "Could not restore permissions on {} on {}.",
                        shown_path(relative),
                        self.machine
                    )
                } else {
                    reason
                }))
            }
        }
    }

    fn restore_target(&self) -> Option<tempest_core::vcs::git_patch::RestoreTarget> {
        use tempest_core::vcs::git_patch::RestoreTarget;
        let machine =
            self.client().machines().ok().and_then(|list| {
                list.into_iter().find(|m| m.name == self.machine && m.is_connected())
            });
        match machine {
            Some(m) if !m.via && !m.target.is_empty() => Some(RestoreTarget::Ssh {
                target: m.target,
                remote_root: self.worktree.clone(),
                machine_id: (!m.id.is_empty()).then_some(m.id),
            }),
            Some(m) => Some(RestoreTarget::HerdrMachine {
                machine: self.machine.clone(),
                remote_root: self.worktree.clone(),
                machine_id: (!m.id.is_empty()).then_some(m.id),
            }),
            None => Some(RestoreTarget::HerdrMachine {
                machine: self.machine.clone(),
                remote_root: self.worktree.clone(),
                machine_id: None,
            }),
        }
    }

    fn current_machine_id(&self) -> Result<Option<String>, VcsError> {
        let machines = self
            .client()
            .machines()
            .map_err(|error| VcsError::new(hc_error(&self.machine, error)))?;
        let Some(found) = machines
            .into_iter()
            .find(|m| m.name == self.machine && m.is_connected() && !m.id.is_empty())
        else {
            return Err(VcsError::new(format!(
                "Could not verify SSH host identity for {}.",
                self.machine
            )));
        };
        Ok(Some(found.id))
    }

    fn read_file_patch_bound(
        &self,
        file_path: &str,
        old_path: Option<&str>,
        staged: bool,
        untracked: bool,
    ) -> Option<Result<tempest_core::vcs::git_patch::ParsedFilePatch, VcsError>> {
        Some(self.read_file_patch_bound_inner(file_path, old_path, staged, untracked))
    }

    fn discard_hunk_atomic(
        &self,
        req: &HunkActionRequest<'_>,
        expected_machine_id: Option<&str>,
    ) -> Option<Result<HunkActionResult, HunkActionError>> {
        if req.action != HunkAction::Discard || req.staged {
            return None;
        }
        Some(self.discard_hunk_atomic_inner(req, expected_machine_id))
    }

    fn restore_patch_atomic(
        &self,
        spec: &RestorePatchSpec<'_>,
    ) -> Result<Option<u32>, RestoreDiscardError> {
        // Fail closed before touching the network if the backup does not carry
        // the originating remote machine's permanent core ID.
        let Some(expected_core_id) = spec.expected_machine_id.filter(|s| !s.is_empty()) else {
            return Err(RestoreDiscardError::UnverifiedRemoteBackup);
        };
        let Some(relative) = self.safe_relative(spec.file_path) else {
            return Err(RestoreDiscardError::InvalidBackup(format!(
                "Path escapes the worktree: {}",
                shown_path(spec.file_path)
            )));
        };
        if spec.exclusive_new_file.is_some() && relative.split('/').any(is_protected_vcs_component)
        {
            return Err(RestoreDiscardError::InvalidBackup(format!(
                "Refusing to restore into protected VCS metadata path: {}",
                shown_path(relative)
            )));
        }
        let (body_bytes, exclusive_mode, exclusive_gid) = match spec.exclusive_new_file {
            Some((bytes, mode, gid)) => (bytes, Some(mode & 0o777), gid),
            None => (spec.patch_bytes, None, None),
        };
        if body_bytes.len() > MAX_REMOTE_BYTES {
            return Err(RestoreDiscardError::Vcs(VcsError::new(
                "Patch exceeds the 8 MB limit for remote SSH host operations.",
            )));
        }
        let meta_json = json!({
            "expected_core_id": expected_core_id,
            "worktree": self.worktree,
            "file_path": relative,
            "exclusive_mode": exclusive_mode,
            "exclusive_gid": exclusive_gid,
        })
        .to_string();
        let wire_line = format!(
            "RESTORE:{}:{}\n",
            base64_encode(meta_json.as_bytes()),
            base64_encode(body_bytes)
        );
        if wire_line.len() > MAX_REMOTE_RESTORE_WIRE_BYTES {
            return Err(RestoreDiscardError::Vcs(VcsError::new(
                "Patch exceeds the remote restore wire limit.",
            )));
        }

        #[cfg(test)]
        if let Some(hook) = self.before_remote_restore_hook.lock().clone() {
            hook();
        }

        // Zero-disclosure bound-channel handshake: start an ephemeral helper
        // carrying ONLY the fixed script and a random nonce, verify its bound
        // channel reports `core.id == expected_core_id`, and ONLY THEN release
        // the restore payload over that bound channel.
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let client = self.client();
        let helper = client
            .run_ephemeral(RunParams {
                argv: vec![
                    "python3".to_owned(),
                    "-c".to_owned(),
                    REMOTE_HANDSHAKE_RESTORE_PYTHON.to_owned(),
                    nonce.clone(),
                ],
                cwd: None,
                env: BTreeMap::new(),
                labels: BTreeMap::from([("tempest.restore-helper".to_owned(), nonce.clone())]),
                cols: 200,
                rows: 24,
                on: Some(self.machine.clone()),
            })
            .map_err(|error| {
                RestoreDiscardError::Vcs(VcsError::new(hc_error(&self.machine, error)))
            })?;

        let (sink, events) = RestoreHelperSink::new();
        let (stream, bound_helper) =
            client.attach_checked(&helper.address, 200, 24, 50, true, Box::new(sink)).map_err(
                |error| RestoreDiscardError::Vcs(VcsError::new(hc_error(&self.machine, error))),
            )?;
        if bound_helper.labels.get("tempest.restore-helper").map(String::as_str)
            != Some(nonce.as_str())
        {
            stream.detach();
            return Err(RestoreDiscardError::MachineMismatch);
        }

        let handshake_deadline = Instant::now() + Duration::from_secs(10);
        let verified = loop {
            let Some(rem) = handshake_deadline.checked_duration_since(Instant::now()) else {
                let _ = stream.write_checked(b"ABORT\n");
                stream.detach();
                return Err(RestoreDiscardError::Vcs(VcsError::new(format!(
                    "Timed out verifying remote host {} before restore.",
                    self.machine
                ))));
            };
            match events.recv_timeout(rem) {
                Ok(RestoreHelperEvent::Ready { core_id, nonce: got_nonce }) => {
                    break got_nonce == nonce && core_id == expected_core_id;
                }
                Ok(RestoreHelperEvent::AckErr { code, message }) => {
                    stream.detach();
                    return Err(match code.as_str() {
                        "target_changed" => RestoreDiscardError::MachineMismatch,
                        _ => RestoreDiscardError::Vcs(VcsError::new(if message.is_empty() {
                            format!("Remote restore helper failed on {}.", self.machine)
                        } else {
                            message
                        })),
                    });
                }
                Ok(RestoreHelperEvent::Closed) | Err(_) => {
                    let _ = stream.write_checked(b"ABORT\n");
                    stream.detach();
                    return Err(RestoreDiscardError::Vcs(VcsError::new(format!(
                        "Remote host {} closed before verifying identity.",
                        self.machine
                    ))));
                }
                Ok(RestoreHelperEvent::AckOk { .. }) => {}
            }
        };
        if !verified {
            let _ = stream.write_checked(b"ABORT\n");
            stream.detach();
            return Err(RestoreDiscardError::MachineMismatch);
        }

        #[cfg(test)]
        if let Some(observer) = self.restore_wire_observer.lock().clone() {
            observer(wire_line.as_bytes());
        }

        for chunk in wire_line.as_bytes().chunks(4096) {
            if let Err(err) = stream.write_checked(chunk) {
                stream.detach();
                return Err(RestoreDiscardError::Vcs(VcsError::new(hc_error(&self.machine, err))));
            }
        }

        let ack_deadline = Instant::now() + GIT_TIMEOUT;
        let outcome = loop {
            let Some(rem) = ack_deadline.checked_duration_since(Instant::now()) else {
                let _ = stream.write_checked(b"ABORT\n");
                break Err(RestoreDiscardError::Vcs(VcsError::new(format!(
                    "Timed out restoring discarded changes on {}.",
                    self.machine
                ))));
            };
            match events.recv_timeout(rem) {
                Ok(RestoreHelperEvent::AckOk { mode_octal }) => {
                    let restored_mode = if mode_octal.is_empty() {
                        None
                    } else {
                        u32::from_str_radix(&mode_octal, 8).ok().map(|m| m & 0o777)
                    };
                    break Ok(restored_mode);
                }
                Ok(RestoreHelperEvent::AckErr { code, message }) => {
                    let err = match code.as_str() {
                        "target_changed" => RestoreDiscardError::MachineMismatch,
                        "does_not_apply" => RestoreDiscardError::DoesNotApply {
                            file_path: shown_path(spec.file_path),
                            detail: message,
                        },
                        _ => RestoreDiscardError::Vcs(VcsError::new(if message.is_empty() {
                            format!("Could not restore discarded changes on {}.", self.machine)
                        } else {
                            message
                        })),
                    };
                    break Err(err);
                }
                Ok(RestoreHelperEvent::Closed) | Err(_) => {
                    break Err(RestoreDiscardError::Vcs(VcsError::new(format!(
                        "Connection to {} closed before confirming restore.",
                        self.machine
                    ))));
                }
                Ok(RestoreHelperEvent::Ready { .. }) => {}
            }
        };
        stream.detach();
        outcome
    }
}

/// Timeout for helper upload/commit steps (binary transfer + checksum check).
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(60);

pub use tempest_control::host_launch::probe_host_helpers;

fn verify_stage_init_reply(machine: &str, expected_stage: &str, reply: &str) -> Result<(), String> {
    if reply != expected_stage {
        return Err(format!(
            "Unexpected staging directory reply from {machine}: got {reply:?}, expected {expected_stage:?}"
        ));
    }
    Ok(())
}

fn verify_live_machine_target(
    client: &HcClient,
    machine: &str,
    expected_target: Option<&str>,
) -> Result<(), String> {
    let Some(want) = expected_target else {
        return Ok(());
    };
    let live = client
        .machines()
        .map_err(|error| format!("Could not verify {machine}: {}", hc_error(machine, error)))?;
    if !live.iter().any(|m| m.name == machine && m.is_connected() && m.target == want) {
        return Err(format!(
            "SSH target for {machine} changed or disconnected during installation; aborted."
        ));
    }
    Ok(())
}

/// Upload verified `tempest` and `tempest-hook` binaries to `machine` over
/// herdr-core in chunks, verify their checksums and `--version` on the host,
/// move them into `~/.local/share/tempest/bin/` with rollback on failure, and
/// re-probe to confirm they run.
///
/// Only call after the user has explicitly agreed.
#[cfg(test)]
pub fn install_host_helpers(
    client: &HcClient,
    machine: &str,
    home: &str,
    helpers: &tempest_core::host_helpers::ResolvedHelpers,
    expected_version: &str,
) -> Result<tempest_core::host_helpers::HostHelpersStatus, String> {
    install_host_helpers_for_target(client, machine, None, home, helpers, expected_version)
}

/// Same as [`install_host_helpers`], additionally re-verifying `expected_target`
/// before stage init, before each upload chunk, before commit, and before the
/// post-install probe so an alias swap aborts immediately.
pub fn install_host_helpers_for_target(
    client: &HcClient,
    machine: &str,
    expected_target: Option<&str>,
    home: &str,
    helpers: &tempest_core::host_helpers::ResolvedHelpers,
    expected_version: &str,
) -> Result<tempest_core::host_helpers::HostHelpersStatus, String> {
    use tempest_core::host_helpers::{
        HELPER_STAGE_APPEND_SCRIPT, HELPER_STAGE_CLEANUP_SCRIPT, HELPER_STAGE_COMMIT_SCRIPT,
        HELPER_STAGE_INIT_SCRIPT, HostHelperPaths, UPLOAD_CHUNK_BYTES, expected_helper_stage_dir,
        sha256_bytes,
    };

    let paths = HostHelperPaths::from_home(home)
        .ok_or_else(|| format!("Invalid remote home directory on {machine}: {home}"))?;
    let tempest_bytes = std::fs::read(&helpers.tempest)
        .map_err(|e| format!("Could not read {}: {e}", helpers.tempest.display()))?;
    let hook_bytes = std::fs::read(&helpers.tempest_hook)
        .map_err(|e| format!("Could not read {}: {e}", helpers.tempest_hook.display()))?;
    let tempest_sha = sha256_bytes(&tempest_bytes);
    let tempest_ck = hosts::posix_cksum(&tempest_bytes);
    let hook_sha = sha256_bytes(&hook_bytes);
    let hook_ck = hosts::posix_cksum(&hook_bytes);

    let token = uuid::Uuid::new_v4().simple().to_string();
    let data_dir = paths.data_dir();
    let bin_dir = paths.bin_dir();
    let expected_stage = expected_helper_stage_dir(&bin_dir, &token)
        .ok_or_else(|| format!("Invalid helper bin directory on {machine}: {bin_dir}"))?;
    verify_live_machine_target(client, machine, expected_target)?;
    let init = client
        .exec_argv(
            Some(machine),
            &["/bin/sh", "-c", HELPER_STAGE_INIT_SCRIPT, "_", &data_dir, &bin_dir, &token],
            None,
            &BTreeMap::new(),
            None,
            FS_TIMEOUT,
        )
        .map_err(|error| hc_error(machine, error))?;
    if !init.succeeded() {
        let reason = stderr_reason(&init.stderr);
        return Err(if reason.is_empty() {
            format!("Could not prepare helper directory on {machine}.")
        } else {
            reason
        });
    }
    // Never trust a staging path returned by the host; verify it matches our
    // locally derived path before dispatching any append or cleanup command.
    verify_stage_init_reply(machine, &expected_stage, &init.text())?;

    let mut preserve_stage_for_recovery = false;
    let upload_result = (|| -> Result<(), String> {
        for (name, bytes) in [("tempest", &tempest_bytes), ("tempest-hook", &hook_bytes)] {
            for chunk in bytes.chunks(UPLOAD_CHUNK_BYTES) {
                verify_live_machine_target(client, machine, expected_target)?;
                let appended = client
                    .exec_argv(
                        Some(machine),
                        &["/bin/sh", "-c", HELPER_STAGE_APPEND_SCRIPT, "_", &bin_dir, &token, name],
                        None,
                        &BTreeMap::new(),
                        Some(chunk),
                        UPLOAD_TIMEOUT,
                    )
                    .map_err(|error| hc_error(machine, error))?;
                if !appended.succeeded() {
                    let reason = stderr_reason(&appended.stderr);
                    return Err(if reason.is_empty() {
                        format!("Failed uploading {name} to {machine}.")
                    } else {
                        reason
                    });
                }
            }
        }
        verify_live_machine_target(client, machine, expected_target)?;
        // Once commit starts, preserve the staging directory by default so a
        // mid-swap timeout, disconnect, or rollback failure (exit 44) can never
        // have its `$stage/prev-tempest` backup deleted by cleanup. Only clear
        // the guard on definitive pre-swap or cleanly-rolled-back exit codes.
        preserve_stage_for_recovery = true;
        let committed = client
            .exec_argv(
                Some(machine),
                &[
                    "/bin/sh",
                    "-c",
                    HELPER_STAGE_COMMIT_SCRIPT,
                    "_",
                    &bin_dir,
                    &token,
                    expected_version,
                    &tempest_sha,
                    &tempest_ck,
                    &hook_sha,
                    &hook_ck,
                ],
                None,
                &BTreeMap::new(),
                None,
                UPLOAD_TIMEOUT,
            )
            .map_err(|error| hc_error(machine, error))?;
        if !committed.succeeded() {
            if !committed.timed_out && matches!(committed.code, Some(1 | 18 | 22 | 41 | 42 | 43)) {
                preserve_stage_for_recovery = false;
            }
            let reason = stderr_reason(&committed.stderr);
            return Err(if reason.is_empty() {
                format!("Failed verifying or installing helpers on {machine}.")
            } else {
                reason
            });
        }
        Ok(())
    })();

    if let Err(error) = upload_result {
        if !preserve_stage_for_recovery
            && verify_live_machine_target(client, machine, expected_target).is_ok()
        {
            let _ = client.exec_argv(
                Some(machine),
                &["/bin/sh", "-c", HELPER_STAGE_CLEANUP_SCRIPT, "_", &bin_dir, &token],
                None,
                &BTreeMap::new(),
                None,
                FS_TIMEOUT,
            );
        }
        return Err(error);
    }

    verify_live_machine_target(client, machine, expected_target)?;
    clear_codex_host_trust_cache(machine);
    probe_host_helpers(client, machine, expected_version)
}

/// Error returned when reading a remote MCP page, distinguishing transient
/// transport/timeout failures from permanent errors (missing file, symlink or
/// FIFO refusal, oversize page, invalid UTF-8, or missing safe reader).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemotePageFetchError {
    pub retryable: bool,
    pub message: String,
}

impl RemotePageFetchError {
    fn retryable(message: String) -> Self {
        Self { retryable: true, message }
    }

    fn permanent(message: String) -> Self {
        Self { retryable: false, message }
    }
}

/// Fetch an HTML page rendered by `tempest mcp` (`show_webpage`, `show_markdown`,
/// `show_mermaid_diagram`) on `machine`, strictly under
/// `$HOME/.local/share/tempest/mcp-pages/<uuid>.html` with `O_NOFOLLOW` /
/// `O_NONBLOCK` checks on every Tempest-managed directory and the file itself.
pub fn fetch_remote_mcp_page_classified(
    client: &HcClient,
    machine: &str,
    known_home: Option<&str>,
    uuid: &str,
) -> Result<String, RemotePageFetchError> {
    use tempest_core::host_helpers::{
        HostHelperPaths, REMOTE_READ_MCP_PAGE_SCRIPT, is_strict_uuid,
    };
    if !is_strict_uuid(uuid) {
        return Err(RemotePageFetchError::permanent("Invalid remote page id".to_owned()));
    }
    let home = match known_home.and_then(HostHelperPaths::from_home) {
        Some(paths) => paths,
        None => {
            let out = client
                .exec(Some(machine), "printf %s \"$HOME\"", None, FS_TIMEOUT)
                .map_err(|error| RemotePageFetchError::retryable(hc_error(machine, error)))?;
            if !out.succeeded() {
                return Err(RemotePageFetchError::retryable(format!(
                    "Could not determine home directory on {machine}."
                )));
            }
            HostHelperPaths::from_home(&out.text()).ok_or_else(|| {
                RemotePageFetchError::permanent(format!("Invalid home directory on {machine}."))
            })?
        }
    };
    let out = client
        .exec_argv(
            Some(machine),
            &["/bin/sh", "-c", REMOTE_READ_MCP_PAGE_SCRIPT, "_", home.home(), uuid],
            None,
            &BTreeMap::new(),
            None,
            FS_TIMEOUT,
        )
        .map_err(|error| RemotePageFetchError::retryable(hc_error(machine, error)))?;
    if out.timed_out {
        return Err(RemotePageFetchError::retryable(format!(
            "Timed out reading remote page {uuid} on {machine}"
        )));
    }
    if out.truncated {
        return Err(RemotePageFetchError::permanent(format!(
            "Remote page {uuid} on {machine} was truncated during transfer"
        )));
    }
    if !out.succeeded() {
        let detail = stderr_reason(&out.stderr);
        return Err(match out.code {
            Some(2) => RemotePageFetchError::permanent(format!(
                "Remote page {uuid} not found on {machine}"
            )),
            Some(18) => RemotePageFetchError::permanent(format!(
                "Refused symlink or non-regular file while reading remote page on {machine}"
            )),
            Some(22) => RemotePageFetchError::permanent(format!(
                "Invalid remote page path or id on {machine}"
            )),
            Some(27) => RemotePageFetchError::permanent(format!(
                "Remote page {uuid} on {machine} exceeds size limit"
            )),
            Some(45) => RemotePageFetchError::permanent(format!(
                "No safe remote page reader available on {machine} (install Tempest helpers or Python 3)"
            )),
            _ if !detail.is_empty() => RemotePageFetchError::retryable(detail),
            _ => RemotePageFetchError::retryable(format!(
                "Could not read remote page {uuid} on {machine}"
            )),
        });
    }
    String::from_utf8(out.stdout).map_err(|_| {
        RemotePageFetchError::permanent(format!(
            "Remote page {uuid} on {machine} was not valid UTF-8"
        ))
    })
}

/// Fetch an HTML page rendered by `tempest mcp` (`show_webpage`, `show_markdown`,
/// `show_mermaid_diagram`) on `machine`, strictly under
/// `$HOME/.local/share/tempest/mcp-pages/<uuid>.html`.
#[cfg(test)]
pub fn fetch_remote_mcp_page(
    client: &HcClient,
    machine: &str,
    known_home: Option<&str>,
    uuid: &str,
) -> Result<String, String> {
    fetch_remote_mcp_page_classified(client, machine, known_home, uuid).map_err(|err| err.message)
}

pub use tempest_control::host_launch::{
    HostAgentLaunchRequest, HostAgentOptions, PreparedHostAgent, clear_codex_host_trust_cache,
    prepare_host_agent_launch, prepare_host_agent_launch_with, probe_remote_omlx,
};

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use tempest_hc::{HcClient, ScratchCore, find_hc};

    /// A scratch local core paired with a scratch "far" core reached through a
    /// script, exactly as `AI_DOCS/ssh-hosts.md` describes.
    pub struct ScratchHost {
        pub client: HcClient,
        pub machine: String,
        // Both cores are stopped when this is dropped, before their
        // directories go: the far one's guard stops the local one first.
        far: FarCore,
        pub local_core: ScratchCore,
        /// Optional isolated `$HOME` on the far core (used when tests install
        /// host helpers or write remote runtime files).
        pub far_home: Option<tempfile::TempDir>,
        _local_state: tempfile::TempDir,
    }

    /// A far core, stopped when this is dropped, as is the local one that
    /// reaches it.
    pub struct FarCore {
        _core: ScratchCore,
        state: tempfile::TempDir,
        session: String,
    }

    impl FarCore {
        /// Have `local_core` reach a new far core as `machine`, with `home`
        /// for its `HOME` if given.
        fn start(
            session: String,
            machine: &str,
            home: Option<&Path>,
            local_core: &ScratchCore,
        ) -> Option<Self> {
            let hc = find_hc(&std::env::var("PATH").unwrap_or_default())?;
            let state = tempfile::Builder::new().prefix("hf").tempdir_in("/tmp").unwrap();
            let core = ScratchCore::watch_far(&hc, &session, state.path(), local_core);
            let script = state.path().join("link.sh");
            let noted = state.path().join("link.pid");
            let home_env = home.map(|dir| format!("HOME={} ", dir.display())).unwrap_or_default();
            std::fs::write(
                &script,
                format!(
                    "[ -e {0}.down ] && exit 1\necho $$ > {0}\nunset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\n{2}XDG_STATE_HOME={1} HC_SOCKET={3} exec sh -c \"$1\"\n",
                    noted.display(),
                    state.path().display(),
                    home_env,
                    tempest_hc::scratch_socket(state.path(), &session).display(),
                ),
            )
            .unwrap();
            let via = format!("sh {}", script.display());
            let client = local_core.connect().unwrap();
            client.add_machine_via(&via, machine, Some(&session)).unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut wait = Duration::from_millis(5);
            while !client.machines().unwrap().iter().any(|m| m.name == machine && m.is_connected())
            {
                assert!(Instant::now() < deadline, "machine never connected");
                std::thread::sleep(wait);
                wait = (wait * 2).min(Duration::from_millis(25));
            }
            Some(Self { _core: core, state, session })
        }
    }

    impl ScratchHost {
        pub fn start(name: &str) -> Option<Self> {
            Self::start_inner(name, false)
        }

        /// Start a scratch host whose far core runs with an isolated temporary
        /// `HOME` directory so helper installs never touch the user's real home.
        pub fn start_with_isolated_home(name: &str) -> Option<Self> {
            Self::start_inner(name, true)
        }

        fn start_inner(name: &str, isolate_home: bool) -> Option<Self> {
            let hc = find_hc(&std::env::var("PATH").unwrap_or_default())?;
            let local_state = tempfile::Builder::new().prefix("hl").tempdir_in("/tmp").unwrap();
            let local_session = format!("t3-app-{name}-{}", std::process::id());
            let local_core = ScratchCore::start(&hc, &local_session, local_state.path()).unwrap();
            let client = local_core.connect().unwrap();

            let far_home = isolate_home
                .then(|| tempfile::Builder::new().prefix("hh").tempdir_in("/tmp").unwrap());
            let machine = "box".to_owned();
            let far_session = format!("t3-far-{name}-{}", std::process::id());
            let home = far_home.as_ref().map(tempfile::TempDir::path);
            let far = FarCore::start(far_session, &machine, home, &local_core)?;
            Some(Self { client, machine, far, local_core, far_home, _local_state: local_state })
        }

        /// Add a second machine, with the same home as the first. Drop it
        /// before this: with it goes the local core.
        pub fn add_machine(&self, machine: &str) -> FarCore {
            let session = format!("{}-{machine}", self.far.session);
            let home = self.far_home.as_ref().map(tempfile::TempDir::path);
            FarCore::start(session, machine, home, &self.local_core).expect("hc is installed")
        }

        pub fn reachable(&self, reachable: bool) {
            let flag = self.far.state.path().join("link.pid.down");
            if reachable {
                let _ = std::fs::remove_file(flag);
            } else {
                std::fs::write(flag, "").unwrap();
            }
        }

        pub fn cut(&self) {
            if let Ok(noted) = std::fs::read_to_string(self.far.state.path().join("link.pid")) {
                let pid = noted.trim();
                let _ = std::process::Command::new("pkill").args(["-P", pid]).status();
                let _ = std::process::Command::new("kill").arg(pid).status();
            }
        }

        pub fn far_state_dir(&self) -> &Path {
            self.far.state.path()
        }

        pub fn far_session_name(&self) -> &str {
            &self.far.session
        }

        pub fn far_socket(&self) -> PathBuf {
            self.far
                .state
                .path()
                .join("herdr-core")
                .join(&self.far.session)
                .join(format!("{}.sock", self.far.session))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use tempest_core::vcs::git_changes::ChangeType;

    fn git(dir: &std::path::Path, args: &[&str]) {
        let done = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap();
        assert!(done.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&done.stderr));
    }

    #[test]
    fn find_in_files_runs_on_a_scratch_host() {
        let Some(host) = test_support::ScratchHost::start("hostfind") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(folder.join("src")).unwrap();
        std::fs::write(folder.join("src/lib.rs"), "pub fn f() {}\n// find Me\n").unwrap();
        std::fs::write(folder.join("notes.txt"), "nothing\n").unwrap();
        let there = folder.to_string_lossy().into_owned();
        let fs = HostFs::new(host.client.clone(), &host.machine);
        let query = |text: &str| find_in_files::Query { text: text.into(), ..Default::default() };

        let found = fs.search(&there, &query("find me"));
        assert_eq!(found.error, None);
        assert_eq!(found.matches.len(), 1, "{found:?}");
        let hit = &found.matches[0];
        assert_eq!(hit.file_path, format!("ssh://box{there}/src/lib.rs"));
        assert_eq!((hit.line_number, hit.line_text.as_str()), (2, "// find Me"));
        assert_eq!(hit.submatches, [(3, 10)]);
        assert_eq!(fs.search(&there, &query("absent")), SearchResult::default());

        // Out of reach: said, not an empty list.
        host.reachable(false);
        host.cut();
        let failed = fs.search(&there, &query("find me"));
        assert!(failed.matches.is_empty());
        assert!(failed.error.is_some(), "{failed:?}");
        host.reachable(true);
    }

    #[test]
    fn a_host_that_runs_windows_is_said_to_and_its_files_are_left_alone() {
        let Some(host) = test_support::ScratchHost::start("hostwin") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        std::fs::write(folder.join("a.txt"), "one\n").unwrap();
        git(&folder, &["init", "-q", "-b", "main"]);
        let windows = tempest_hc::WindowsMachine {
            arch: "x86_64".into(),
            home: "C:/Users/me".into(),
            git_root: Some("C:/Program Files/Git".into()),
        };
        host.client.remember_windows(&host.machine, windows).unwrap();

        // All of it would work on this machine, if it were tried.
        let there = folder.to_string_lossy().into_owned();
        let (file, new) = (format!("{there}/a.txt"), format!("{there}/new.txt"));
        let fs = HostFs::new(host.client.clone(), &host.machine);
        let why = "box runs Windows, where Tempest cannot do this yet".to_owned();
        assert_eq!(fs.read_file_checked(&file), Err(RemoteReadError::Other(why.clone())));
        assert_eq!(fs.file_stat(&file), None);
        let other = Err(RemoteWriteError::Other(why.clone()));
        assert_eq!(fs.write_file_checked(&file, b"two\n", None), other);
        assert_eq!(fs.write_file_checked(&new, b"two\n", Some("MISSING")), other);
        let read = fs.read_contained_regular_file(&there, "a.txt", 1024);
        assert!(matches!(read, Err(said) if said == why));
        let git = RemoteGit::new(host.client.clone(), &host.machine, &there);
        assert_eq!(GitChanges::on_host(&git).status().unwrap_err().0, why);
        assert_eq!(std::fs::read_to_string(folder.join("a.txt")).unwrap(), "one\n");
        assert!(!folder.join("new.txt").exists());
    }

    #[test]
    fn what_the_core_says_is_shown_without_passwords() {
        for address in [
            "https://sam:demo-pass@example.test/repo",
            r"https:\/\/sam:demo-pass@example.test\/repo",
        ] {
            let message = format!("Cannot open {address}");
            let said = hc_error("box", HcError::Refused { kind: "blocked".into(), message });
            assert!(said.contains("example.test/repo") && !said.contains("demo-pass"), "{said}");
        }
        for (message, secret) in [
            ("proxy rejected Authorization: Bearer demo-token-12345", "demo-token-12345"),
            ("proxy rejected Authorization: Basic dXNlcjpwYXNz", "dXNlcjpwYXNz"),
            ("Proxy-Authorization: Basic dXNlcjpwYXNz", "dXNlcjpwYXNz"),
            ("header X-Api-Key: secret-key-12345", "secret-key-12345"),
        ] {
            let said = hc_error(
                "box",
                HcError::Refused { kind: "blocked".into(), message: message.into() },
            );
            assert!(!said.contains(secret) && said.contains('…'), "{said}");
            let from_stderr = stderr_reason(message.as_bytes());
            assert!(!from_stderr.contains(secret) && from_stderr.contains('…'), "{from_stderr}");
        }
        assert_eq!(
            shown_path("/srv/Authorization: Basic dXNlcjpwYXNz"),
            "/srv/Authorization: Basic …"
        );
        assert_eq!(
            shown_path("/srv/Authorization: Basic dXNlcjp/wYXNz"),
            "/srv/Authorization: Basic …"
        );
        assert_eq!(shown_path("/srv/X-Api-Key: orchid-pass/orchid-pass"), "/srv/X-Api-Key: …");
        assert_eq!(
            shown_path("/srv/Authorization=Basic dXNlcjpwYXNz"),
            "/srv/Authorization=Basic …"
        );
        assert_eq!(
            stderr_reason(b"cd: /srv/Authorization=Basic dXNlcjpwYXNz: No such file or directory"),
            "cd: /srv/Authorization=Basic … No such file or directory"
        );
        assert_eq!(
            tempest_core::redact::without_secrets_in_command(
                "git",
                &[
                    "diff",
                    "--",
                    "apikey=orchid-pass",
                    "/srv/Authorization: Basic dXNlcjpwYXNz",
                    "dXNlcjpwYXNz",
                ],
            ),
            "git diff -- apikey=… /srv/Authorization: Basic … …"
        );
        let (mut sink, rx) = DiscardHelperSink::new();
        sink.data(
            b"READ_ERR:docs/Authorization: Basic dXNlcjpwYXNz is too large to diff.;ACK:ERR:error: docs/Authorization: Basic dXNlcjp/wYXNz: patch does not apply;",
        );
        assert!(matches!(
            rx.recv().unwrap(),
            DiscardHelperEvent::ReadErr { message } if message == "docs/Authorization: Basic …"
        ));
        assert!(matches!(
            rx.recv().unwrap(),
            DiscardHelperEvent::AckErr { message } if message == "error: docs/Authorization: Basic …"
        ));
        let (mut restore_sink, restore_rx) = RestoreHelperSink::new();
        restore_sink.data(
            b"ACK:ERR:does_not_apply:error: docs/Authorization: Basic dXNlcjpwYXNz: patch does not apply;",
        );
        assert!(matches!(
            restore_rx.recv().unwrap(),
            RestoreHelperEvent::AckErr { code, message }
                if code == "does_not_apply" && message == "error: docs/Authorization: Basic …"
        ));
        assert_eq!(complete_stderr_bytes(b"invalid credential 'orchid-41", true), b"");
        assert_eq!(
            complete_stderr_bytes(b"rg: failed\ninvalid credential 'orchid-41", true),
            b"rg: failed\n"
        );
        assert_eq!(
            complete_stderr_bytes(b"invalid credential 'orchid-41", false),
            b"invalid credential 'orchid-41"
        );
    }

    #[test]
    fn a_folders_changes_are_from_the_trunk_or_without_one_from_the_last_commit() {
        let Some(host) = test_support::ScratchHost::start("hostwork") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap();
        let commit = ["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qam", "more"];
        git(&repo, &["init", "-q", "-b", "production"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &commit);
        std::fs::write(repo.join("a.txt"), "one\ntwo\n").unwrap();
        let there = RemoteGit::new(host.client.clone(), &host.machine, repo.to_string_lossy());
        let ask = || {
            let (branch, diff) = there.branch_and_changes().unwrap();
            let diff = diff.expect("counted");
            (branch.unwrap(), diff.additions, diff.deletions, diff.files_changed)
        };
        assert_eq!(ask(), ("production".to_owned(), 1, 0, 1));
        git(&repo, &["branch", "main"]);
        git(&repo, &commit);
        std::fs::write(repo.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        assert_eq!(ask(), ("production".to_owned(), 2, 0, 1));
        git(&repo, &["checkout", "-q", "-b", "release\u{a0}"]);
        assert_eq!(ask().0, "release\u{a0}");
    }

    #[test]
    fn remote_fs_and_git_work_over_a_scratch_host() {
        let Some(host) = test_support::ScratchHost::start("hostfs") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "Tester"]);
        git(&repo, &["config", "user.email", "t@example.com"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join(".gitignore"), "*.log\n").unwrap();
        std::fs::write(repo.join("notes.txt"), "one\ntwo\n").unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "first"]);
        std::fs::write(repo.join("debug.log"), "ignored\n").unwrap();

        let repo_str = repo.to_string_lossy().into_owned();
        let fs = HostFs::new(host.client.clone(), &host.machine);

        // Directory listing marks gitignored files and uses ssh:// paths.
        let entries = fs.list_dir(&repo_str, &repo_str).unwrap();
        let log = entries.iter().find(|e| e.name == "debug.log").unwrap();
        assert!(log.is_ignored);
        assert_eq!(log.full_path, format!("ssh://box{repo_str}/debug.log"));
        assert!(!entries.iter().find(|e| e.name == "notes.txt").unwrap().is_ignored);

        // Create file and directory, refuse duplicates and symlink escapes, delete safely.
        let made = fs.create_file(&repo_str, &repo_str, "fresh.txt").unwrap();
        assert_eq!(made, format!("ssh://box{repo_str}/fresh.txt"));
        assert_eq!(
            fs.create_file(&repo_str, &repo_str, "fresh.txt"),
            Err(FsError::Exists("File already exists"))
        );
        let subdir = fs.create_directory(&repo_str, &repo_str, "extra").unwrap();
        assert_eq!(subdir, format!("ssh://box{repo_str}/extra"));
        // Refusing to delete the worktree root itself.
        assert!(fs.delete_entry(&repo_str, &repo_str).is_err());
        fs.delete_entry(&format!("{repo_str}/extra"), &repo_str).unwrap();
        assert!(!repo.join("extra").exists());

        // Ancestor symlink escape is blocked for both create and delete.
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("keep.txt"), "safe\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), repo.join("escape")).unwrap();
        assert!(fs.create_file(&repo_str, &format!("{repo_str}/escape"), "x.txt").is_err());
        assert!(fs.delete_entry(&format!("{repo_str}/escape/keep.txt"), &repo_str).is_err());
        assert!(outside.path().join("keep.txt").exists());
        // Deleting the symlink itself removes the link and spares the outside dir.
        fs.delete_entry(&format!("{repo_str}/escape"), &repo_str).unwrap();
        assert!(repo.join("escape").symlink_metadata().is_err());
        assert!(outside.path().join("keep.txt").exists());

        // Read, cksum-guarded write (catches same-size same-second edits and missing files).
        let notes = format!("{repo_str}/notes.txt");
        let (text, stamp1) = fs.read_file(&notes).unwrap();
        assert_eq!(text, "one\ntwo\n");
        let stamp2 = fs.write_file_checked(&notes, b"one\nTWO\n", Some(&stamp1.cksum)).unwrap();
        assert_ne!(stamp1.cksum, stamp2.cksum);
        // Same-size edit on the host in the same second is caught by cksum.
        std::fs::write(repo.join("notes.txt"), "ONE\ntwo\n").unwrap();
        assert_eq!(
            fs.write_file_checked(&notes, b"clobber\n", Some(&stamp2.cksum)),
            Err(RemoteWriteError::ChangedOnDisk)
        );
        assert_eq!(std::fs::read_to_string(repo.join("notes.txt")).unwrap(), "ONE\ntwo\n");
        // Forced save after acknowledging conflict succeeds.
        let _stamp3 = fs.write_file_checked(&notes, b"one\nTWO\n", None).unwrap();
        assert_eq!(fs.committed_content(&notes).as_deref(), Some("one\ntwo\n"));
        assert_eq!(fs.committed_content(&format!("{repo_str}/fresh.txt")).as_deref(), Some(""));

        // Read-only file is refused.
        std::fs::set_permissions(repo.join("fresh.txt"), std::fs::Permissions::from_mode(0o444))
            .unwrap();
        assert_eq!(
            fs.write_file_checked(&format!("{repo_str}/fresh.txt"), b"x", None),
            Err(RemoteWriteError::PermissionDenied)
        );
        std::fs::set_permissions(repo.join("fresh.txt"), std::fs::Permissions::from_mode(0o644))
            .unwrap();

        // Go to File listing respects gitignore.
        let listed = fs.list_files(&repo_str);
        assert!(
            listed.contains(&"notes.txt".to_owned()) && listed.contains(&"src/lib.rs".to_owned())
        );
        assert!(!listed.contains(&"debug.log".to_owned()));

        // RemoteGit refuses a folder below the repository root (prevents acting on wrong paths).
        let sub_git = RemoteGit::new(host.client.clone(), &host.machine, format!("{repo_str}/src"));
        assert!(
            GitChanges::on_host(&sub_git)
                .status()
                .unwrap_err()
                .0
                .contains("Add the repository root folder")
        );

        // RemoteGit at repo root: status, diff, hunk stage/unstage/discard, stage, commit, revert.
        let remote_git = RemoteGit::new(host.client.clone(), &host.machine, &repo_str);
        let changes = GitChanges::on_host(&remote_git);
        let status = changes.status().unwrap();
        assert_eq!(status.branch, "main");
        assert!(status.files.iter().any(|f| {
            f.path == "notes.txt" && f.change_type == ChangeType::Modified && !f.staged
        }));
        assert!(
            status
                .files
                .iter()
                .any(|f| f.path == "fresh.txt" && f.change_type == ChangeType::Untracked)
        );

        let diff = changes.file_diff("notes.txt", false);
        assert_eq!(
            (diff.original_content.as_str(), diff.modified_content.as_str()),
            ("one\ntwo\n", "one\nTWO\n")
        );

        // Hunk stage and unstage over `RemoteGit` via `machine.exec` stdin.
        let patch = changes.file_patch("notes.txt", None, false, false).unwrap();
        assert_eq!(patch.hunks.len(), 1);
        changes
            .apply_hunk_action(&tempest_core::vcs::git_changes::HunkActionRequest {
                path: "notes.txt",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: None,
                action: tempest_core::vcs::git_patch::HunkAction::Stage,
                expected_fingerprint: &patch.fingerprint,
                backup_dir: None,
                worktree_label: "remote",
            })
            .unwrap();
        assert!(changes.status().unwrap().files.iter().any(|f| f.path == "notes.txt" && f.staged));
        let staged_patch = changes.file_patch("notes.txt", None, true, false).unwrap();
        changes
            .apply_hunk_action(&tempest_core::vcs::git_changes::HunkActionRequest {
                path: "notes.txt",
                old_path: None,
                staged: true,
                untracked: false,
                hunk_index: 0,
                selected_lines: None,
                action: tempest_core::vcs::git_patch::HunkAction::Unstage,
                expected_fingerprint: &staged_patch.fingerprint,
                backup_dir: None,
                worktree_label: "remote",
            })
            .unwrap();
        assert!(changes.status().unwrap().files.iter().any(|f| f.path == "notes.txt" && !f.staged));

        // Hunk discard over `RemoteGit` saves a local backup with SSH restore
        // command and reverts the remote file cleanly.
        let backups = tempfile::tempdir().unwrap();
        let host_label = tempest_core::hosts::host_path(&host.machine, &repo_str).unwrap();
        let pre_discard = changes.file_patch("notes.txt", None, false, false).unwrap();
        let discard_res = changes
            .apply_hunk_action_with_machine(
                &tempest_core::vcs::git_changes::HunkActionRequest {
                    path: "notes.txt",
                    old_path: None,
                    staged: false,
                    untracked: false,
                    hunk_index: 0,
                    selected_lines: None,
                    action: tempest_core::vcs::git_patch::HunkAction::Discard,
                    expected_fingerprint: &pre_discard.fingerprint,
                    backup_dir: Some(backups.path()),
                    worktree_label: &host_label,
                },
                pre_discard.source_machine_id.as_deref(),
            )
            .unwrap();
        assert_eq!(std::fs::read_to_string(repo.join("notes.txt")).unwrap(), "one\ntwo\n");
        let backup_path = discard_res.backup_path.unwrap();
        let backup_contents = std::fs::read_to_string(&backup_path).unwrap();
        // ScratchHost connects via custom `via` transport, so header must not guess `ssh 'box'`.
        assert!(!backup_contents.contains("ssh 'box'"), "backup_contents={backup_contents}");
        // Re-apply the backup through the verified `RemoteGit` transport (`machine.exec` stdin)!
        let restored =
            changes.restore_discard_backup_for_worktree(&backup_path, Some(&host_label)).unwrap();
        assert_eq!(restored.file_path, "notes.txt");
        assert_eq!(std::fs::read_to_string(repo.join("notes.txt")).unwrap(), "one\nTWO\n");
        let listed_remote =
            tempest_core::vcs::git_patch::list_discard_backups(backups.path(), Some(&host_label))
                .unwrap();
        assert_eq!(listed_remote.len(), 1);
        assert!(listed_remote[0].restored_at_ms.is_some());

        // Wholly discarding a private `0600` untracked file on a remote host and
        // restoring it through `RemoteGit` preserves its exact `0600` mode.
        let secret_remote = repo.join("remote_secret.env");
        std::fs::write(&secret_remote, "TOKEN=abc\n").unwrap();
        std::fs::set_permissions(&secret_remote, std::fs::Permissions::from_mode(0o600)).unwrap();
        let secret_patch = changes.file_patch("remote_secret.env", None, false, true).unwrap();
        assert_eq!(secret_patch.untracked_unix_mode, Some(0o600));
        let secret_discard = changes
            .apply_hunk_action_with_machine(
                &tempest_core::vcs::git_changes::HunkActionRequest {
                    path: "remote_secret.env",
                    old_path: None,
                    staged: false,
                    untracked: true,
                    hunk_index: 0,
                    selected_lines: None,
                    action: tempest_core::vcs::git_patch::HunkAction::Discard,
                    expected_fingerprint: &secret_patch.fingerprint,
                    backup_dir: Some(backups.path()),
                    worktree_label: &host_label,
                },
                secret_patch.source_machine_id.as_deref(),
            )
            .unwrap();
        assert!(!secret_remote.exists());
        let secret_backup = secret_discard.backup_path.unwrap();
        let secret_restored =
            changes.restore_discard_backup_for_worktree(&secret_backup, Some(&host_label)).unwrap();
        assert_eq!(secret_restored.mode_restored, Some(0o600));
        assert_eq!(std::fs::read_to_string(&secret_remote).unwrap(), "TOKEN=abc\n");
        let restored_mode = std::fs::metadata(&secret_remote).unwrap().permissions().mode() & 0o777;
        assert_eq!(restored_mode, 0o600);
        std::fs::remove_file(&secret_remote).unwrap();

        // Remote checked reads distinguish confirmed absence from binary errors,
        // and `write_file_checked(..., Some("MISSING"))` refuses to overwrite a
        // recreated remote file.
        let ephem_local = repo.join("ephemeral.txt");
        let ephem_remote = format!("{repo_str}/ephemeral.txt");
        assert_eq!(fs.read_file_checked(&ephem_remote), Err(RemoteReadError::Missing));
        // Invalid UTF-8 / binary bytes fail as `Other` (never `Missing`).
        std::fs::write(&ephem_local, [0xffu8, 0xfe, 0x00, 0x01]).unwrap();
        assert!(matches!(fs.read_file_checked(&ephem_remote), Err(RemoteReadError::Other(_))));
        // Unreadable file also fails as `Other` (never `Missing`).
        std::fs::write(&ephem_local, "secret\n").unwrap();
        std::fs::set_permissions(&ephem_local, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(matches!(fs.read_file_checked(&ephem_remote), Err(RemoteReadError::Other(_))));
        std::fs::set_permissions(&ephem_local, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(&ephem_local, "recreated on host\n").unwrap();
        assert_eq!(
            fs.write_file_checked(&ephem_remote, b"old buffer\n", Some("MISSING")),
            Err(RemoteWriteError::ChangedOnDisk)
        );
        assert_eq!(std::fs::read_to_string(&ephem_local).unwrap(), "recreated on host\n");
        std::fs::remove_file(&ephem_local).unwrap();
        assert!(
            fs.write_file_checked(&ephem_remote, b"recreated by save\n", Some("MISSING")).is_ok()
        );
        assert_eq!(std::fs::read_to_string(&ephem_local).unwrap(), "recreated by save\n");
        std::fs::remove_file(&ephem_local).unwrap();

        // Race test: another process creates the remote file AFTER the temp file
        // is written/synced and BEFORE `os.link` publishes it. Must return
        // `ChangedOnDisk` and leave the competing file untouched!
        let racing_script = CREATE_EXCLUSIVE_PYTHON
            .replace("# __BEFORE_PUBLISH__", "open(dest, 'wb').write(b'competing creator\\n')");
        assert_eq!(
            fs.write_file_exclusive_script(&racing_script, &ephem_remote, b"my buffer\n"),
            Err(RemoteWriteError::ChangedOnDisk)
        );
        assert_eq!(std::fs::read_to_string(&ephem_local).unwrap(), "competing creator\n");
        std::fs::remove_file(&ephem_local).unwrap();

        // Remote `file_patch` refuses an external symlink without reading it.
        let ext_secret = tempfile::tempdir().unwrap();
        std::fs::write(ext_secret.path().join("secret.txt"), "top secret\n").unwrap();
        std::os::unix::fs::symlink(ext_secret.path().join("secret.txt"), repo.join("escape.txt"))
            .unwrap();
        assert!(changes.file_patch("escape.txt", None, false, true).is_err());
        std::fs::remove_file(repo.join("escape.txt")).unwrap();

        changes.stage(&["notes.txt".into()]).unwrap();
        let hash = changes.commit("update notes", false).unwrap();
        assert!(hash.is_some());
        let (commits, _) = changes.recent_commits(5).unwrap();
        assert_eq!(commits[0].message, "update notes");

        // Revert untracked file removes it on the host.
        changes.revert(&["fresh.txt".into()]).unwrap();
        assert!(!repo.join("fresh.txt").exists());
        assert!(changes.status().unwrap().files.is_empty());
    }

    struct TestSecrets;

    impl tempest_core::secrets::SecretStore for TestSecrets {
        fn set(&self, _: &str, _: &str) -> Result<(), tempest_core::secrets::SecretError> {
            Ok(())
        }
        fn get(&self, name: &str) -> Result<Option<String>, tempest_core::secrets::SecretError> {
            Ok((name == "OPENAI_API_KEY").then(|| "sk-test-secret".to_owned()))
        }
        fn delete(&self, _: &str) -> Result<(), tempest_core::secrets::SecretError> {
            Ok(())
        }
    }

    #[test]
    fn host_helpers_probe_install_prepare_and_remote_page_fetch_work_over_scratch_host() {
        use tempest_core::config::AppConfig;
        use tempest_core::host_helpers::{
            HelperSourceKind, HostHelperPaths, HostHelpersStatus, ResolvedHelpers,
        };

        let Some(host) = test_support::ScratchHost::start_with_isolated_home("helpers") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let far_home = host.far_home.as_ref().unwrap().path().canonicalize().unwrap();
        let far_home_str = far_home.to_string_lossy().into_owned();
        let version = env!("CARGO_PKG_VERSION");

        // 1. Fresh host reports Missing and installs nothing.
        let initial = probe_host_helpers(&host.client, &host.machine, version).unwrap();
        assert!(matches!(initial, HostHelpersStatus::Missing { .. }), "{initial:?}");
        assert!(!far_home.join(".local/share/tempest/bin/tempest").exists());

        // 2. Without helpers, agent launch falls back gracefully and NEVER forwards secrets by default.
        let project = far_home.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let project_str = project.to_string_lossy().into_owned();
        let worktree = format!("ssh://{}{project_str}", host.machine);
        let config = AppConfig {
            codex_env_var_names: Some(vec!["OPENAI_API_KEY".into()]),
            ..Default::default()
        };

        let no_helpers = prepare_host_agent_launch(
            &host.client,
            &HostAgentLaunchRequest {
                machine: &host.machine,
                remote_folder: &project_str,
                remote_cwd: &project_str,
                worktree_path: &worktree,
                folder_name: "proj",
                terminal_id: "11111111-2222-3333-4444-555555555555",
                kind: "codex",
                resume: false,
                session_id: None,
                require_exact_session: false,
                expected_session_sha256: None,
                prompt: None,
                config: &config,
                forward_keys: false,
                secrets: Some(&TestSecrets),
                known_helpers: Some(initial.clone()),
            },
        )
        .unwrap();
        assert!(!no_helpers.command.hooks_active);
        assert!(
            no_helpers
                .command
                .hooks_disabled_reason
                .as_deref()
                .is_some_and(|r| r.contains("not installed"))
        );
        assert!(!no_helpers.command.env.contains_key("OPENAI_API_KEY"));

        // 3. Install helper binaries over herdr-core (chunked upload + checksum verify + atomic mv).
        let src_dir = tempfile::tempdir().unwrap();
        let stub_tempest = src_dir.path().join("tempest");
        let stub_hook = src_dir.path().join("tempest-hook");
        std::fs::write(&stub_tempest, format!("#!/bin/sh\necho 'tempest {version} (dev)'\n"))
            .unwrap();
        std::fs::write(&stub_hook, format!("#!/bin/sh\necho 'tempest-hook {version}'\n")).unwrap();
        let resolved = ResolvedHelpers {
            tempest: stub_tempest,
            tempest_hook: stub_hook,
            source: HelperSourceKind::LocalApp,
        };
        let installed =
            install_host_helpers(&host.client, &host.machine, &far_home_str, &resolved, version)
                .unwrap();
        assert!(installed.is_ready(), "{installed:?}");

        // 4. Version mismatch is detected cleanly and refused for injection until updated.
        std::fs::write(
            far_home.join(".local/share/tempest/bin/tempest-hook"),
            "#!/bin/sh\necho 'tempest-hook 0.1.0'\n",
        )
        .unwrap();
        let mismatch = probe_host_helpers(&host.client, &host.machine, version).unwrap();
        assert!(matches!(mismatch, HostHelpersStatus::VersionMismatch { .. }), "{mismatch:?}");
        let on_mismatch = prepare_host_agent_launch(
            &host.client,
            &HostAgentLaunchRequest {
                machine: &host.machine,
                remote_folder: &project_str,
                remote_cwd: &project_str,
                worktree_path: &worktree,
                folder_name: "proj",
                terminal_id: "11111111-2222-3333-4444-555555555555",
                kind: "claude",
                resume: false,
                session_id: None,
                require_exact_session: false,
                expected_session_sha256: None,
                prompt: None,
                config: &config,
                forward_keys: false,
                secrets: None,
                known_helpers: Some(mismatch),
            },
        )
        .unwrap();
        assert!(!on_mismatch.command.hooks_active);

        // Re-install fixes the mismatch.
        let ready =
            install_host_helpers(&host.client, &host.machine, &far_home_str, &resolved, version)
                .unwrap();
        assert!(ready.is_ready());

        // 5. With helpers Ready: Claude gets hooks, MCP config, and verified session resume.
        let claude_sess = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let claude_proj = far_home
            .join(".claude/projects")
            .join(tempest_core::agents::claude_project_dir_name(&project_str));
        std::fs::create_dir_all(&claude_proj).unwrap();
        std::fs::write(claude_proj.join(format!("{claude_sess}.jsonl")), "{}\n").unwrap();
        let claude = prepare_host_agent_launch(
            &host.client,
            &HostAgentLaunchRequest {
                machine: &host.machine,
                remote_folder: &project_str,
                remote_cwd: &project_str,
                worktree_path: &worktree,
                folder_name: "proj",
                terminal_id: "11111111-2222-3333-4444-555555555555",
                kind: "claude",
                resume: true,
                session_id: Some(claude_sess),
                require_exact_session: false,
                expected_session_sha256: None,
                prompt: None,
                config: &config,
                forward_keys: false,
                secrets: Some(&TestSecrets),
                known_helpers: Some(ready.clone()),
            },
        )
        .unwrap();
        assert!(
            claude.command.hooks_active,
            "expected hooks_active, disabled_reason={:?}, helpers={:?}",
            claude.command.hooks_disabled_reason, ready
        );
        assert!(claude.command.mcp_active);
        assert!(claude.command.command[2].contains("--resume"));
        assert!(claude.command.command[2].contains(claude_sess));
        assert!(claude.command.command[2].contains("--settings"));
        assert!(claude.command.command[2].contains("--mcp-config"));
        let runtime_dir = std::path::PathBuf::from(
            HostHelperPaths::from_home(&far_home_str).unwrap().runtime_dir(),
        );
        let claude_settings_files: Vec<_> = std::fs::read_dir(&runtime_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("settings-"))
            .collect();
        assert_eq!(claude_settings_files.len(), 1);
        let remote_claude_settings: serde_json::Value =
            serde_json::from_slice(&std::fs::read(claude_settings_files[0].path()).unwrap())
                .unwrap();
        assert_eq!(
            remote_claude_settings["permissions"]["allow"],
            serde_json::json!(["mcp__tempest__*"])
        );
        assert_eq!(claude.command.env["TEMPEST_HOST_MACHINE"], host.machine);
        assert_eq!(claude.command.env["TEMPEST_HOST_FOLDER"], project_str);

        // 6. Opt-in Keychain forwarding sends secret in env only when forward_keys=true.
        let with_keys = prepare_host_agent_launch(
            &host.client,
            &HostAgentLaunchRequest {
                machine: &host.machine,
                remote_folder: &project_str,
                remote_cwd: &project_str,
                worktree_path: &worktree,
                folder_name: "proj",
                terminal_id: "11111111-2222-3333-4444-555555555555",
                kind: "codex",
                resume: false,
                session_id: None,
                require_exact_session: false,
                expected_session_sha256: None,
                prompt: None,
                config: &config,
                forward_keys: true,
                secrets: Some(&TestSecrets),
                known_helpers: Some(ready.clone()),
            },
        )
        .unwrap();
        assert_eq!(
            with_keys.command.env.get("OPENAI_API_KEY").map(String::as_str),
            Some("sk-test-secret")
        );
        assert_eq!(
            with_keys.command.env.get(tempest_core::agents::GIVEN_ENV_NAMES).map(String::as_str),
            Some("OPENAI_API_KEY")
        );
        assert!(!with_keys.command.command[2].contains("sk-test-secret"));

        // 7. Remote MCP page fetch reads strict UUID from ~/.local/share/tempest/mcp-pages/.
        let helper_paths = HostHelperPaths::from_home(&far_home_str).unwrap();
        let pages_dir = std::path::PathBuf::from(helper_paths.mcp_pages_dir());
        std::fs::create_dir_all(&pages_dir).unwrap();
        let page_id = "22222222-3333-4444-5555-666666666666";
        std::fs::write(pages_dir.join(format!("{page_id}.html")), "<h1>Remote Page</h1>").unwrap();
        let fetched =
            fetch_remote_mcp_page(&host.client, &host.machine, Some(&far_home_str), page_id)
                .unwrap();
        assert_eq!(fetched, "<h1>Remote Page</h1>");
        assert!(
            fetch_remote_mcp_page(
                &host.client,
                &host.machine,
                Some(&far_home_str),
                "../etc/passwd"
            )
            .is_err()
        );

        // 8. Symlinked remote page file and symlinked mcp-pages dir are refused.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let secret_outside = far_home.join("secret.txt");
            std::fs::write(&secret_outside, "top-secret").unwrap();
            let linked_id = "33333333-4444-5555-6666-777777777777";
            symlink(&secret_outside, pages_dir.join(format!("{linked_id}.html"))).unwrap();
            assert!(
                fetch_remote_mcp_page(&host.client, &host.machine, Some(&far_home_str), linked_id)
                    .is_err()
            );
            let backup_pages = far_home.join("pages-real");
            std::fs::rename(&pages_dir, &backup_pages).unwrap();
            symlink(&backup_pages, &pages_dir).unwrap();
            assert!(
                fetch_remote_mcp_page(&host.client, &host.machine, Some(&far_home_str), page_id)
                    .is_err()
            );
            std::fs::remove_file(&pages_dir).unwrap();
            std::fs::rename(&backup_pages, &pages_dir).unwrap();
        }

        // 9. Confirmed missing exact session starts fresh (no -c / --resume).
        let missing_claude = prepare_host_agent_launch(
            &host.client,
            &HostAgentLaunchRequest {
                machine: &host.machine,
                remote_folder: &project_str,
                remote_cwd: &project_str,
                worktree_path: &worktree,
                folder_name: "proj",
                terminal_id: "11111111-2222-3333-4444-555555555555",
                kind: "claude",
                resume: true,
                session_id: Some("00000000-0000-0000-0000-000000000000"),
                require_exact_session: false,
                expected_session_sha256: None,
                prompt: None,
                config: &config,
                forward_keys: false,
                secrets: None,
                known_helpers: Some(ready.clone()),
            },
        )
        .unwrap();
        assert!(!missing_claude.command.command[2].contains("--resume"));
        assert!(!missing_claude.command.command[2].contains("claude '-c'"));
        assert!(!missing_claude.command.command[2].contains("claude -c"));

        // 10. Antigravity hook injection uses a private leaf dir (no shared parent)
        //     under /tmp or /var/tmp whose canonical path sorts after the project dir,
        //     and preserves existing remote permissions while allowing Tempest MCP.
        let remote_agy_settings_dir = far_home.join(".gemini/antigravity-cli");
        std::fs::create_dir_all(&remote_agy_settings_dir).unwrap();
        std::fs::write(
            remote_agy_settings_dir.join("settings.json"),
            r#"{"permissions":{"allow":["command(git)"],"deny":["command(rm -rf)"]},"customProvider":{"secret":"host-only-token"}}"#,
        )
        .unwrap();
        let agy_proj = far_home.join("a-proj");
        std::fs::create_dir_all(&agy_proj).unwrap();
        let agy_proj_str = agy_proj.to_string_lossy().into_owned();
        let agy = prepare_host_agent_launch(
            &host.client,
            &HostAgentLaunchRequest {
                machine: &host.machine,
                remote_folder: &agy_proj_str,
                remote_cwd: &agy_proj_str,
                worktree_path: &format!("ssh://{}{agy_proj_str}", host.machine),
                folder_name: "a-proj",
                terminal_id: "11111111-2222-3333-4444-555555555555",
                kind: "antigravity",
                resume: false,
                session_id: None,
                require_exact_session: false,
                expected_session_sha256: None,
                prompt: None,
                config: &config,
                forward_keys: false,
                secrets: None,
                known_helpers: Some(ready.clone()),
            },
        )
        .unwrap();
        if agy.command.hooks_active {
            assert!(!agy.command.command[2].contains("/tempest-agy/"));
            assert!(agy.command.command[2].contains("--add-dir"));
            if agy.command.mcp_active {
                assert!(
                    !agy.command.command[2].contains("command(git)")
                        && !agy.command.command[2].contains("command(rm -rf)")
                        && !agy.command.command[2].contains("host-only-token"),
                    "remote permission rules and unrelated fields must not appear in argv: {}",
                    agy.command.command[2]
                );
                let agy_settings_files: Vec<_> = std::fs::read_dir(&runtime_dir)
                    .unwrap()
                    .filter_map(Result::ok)
                    .filter(|entry| {
                        entry.file_name().to_string_lossy().starts_with("agy-settings-")
                    })
                    .collect();
                assert_eq!(agy_settings_files.len(), 1);
                let agy_settings_path = agy_settings_files[0].path();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    assert_eq!(
                        agy_settings_path.metadata().unwrap().permissions().mode() & 0o777,
                        0o600
                    );
                }
                let agy_settings_name = agy_settings_path.file_name().unwrap().to_string_lossy();
                assert!(
                    agy.command.command[2].contains(agy_settings_name.as_ref()),
                    "argv should reference the private remote settings file {agy_settings_name}: {}",
                    agy.command.command[2]
                );
                let agy_settings: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(&agy_settings_path).unwrap()).unwrap();
                assert_eq!(
                    agy_settings["permissions"]["allow"],
                    serde_json::json!(["command(git)", "mcp(tempest/*)"])
                );
                assert_eq!(
                    agy_settings["permissions"]["deny"],
                    serde_json::json!(["command(rm -rf)"])
                );
                assert!(agy_settings.get("customProvider").is_none());
            }
        }

        // Change Review is offered there as the setting here says: told to the
        // host's `tempest mcp`, and as a command where the agent has those.
        let runtime = std::path::PathBuf::from(
            HostHelperPaths::from_home(&far_home_str).unwrap().runtime_dir(),
        );
        use tempest_core::config::{ChangeReviewMode, McpToolConfig};
        for mode in [ChangeReviewMode::Always, ChangeReviewMode::Off] {
            let on = mode != ChangeReviewMode::Off;
            // With every other tool off, the server is there for it alone.
            let config = AppConfig {
                change_review: Some(mode),
                mcp_tools: Some(McpToolConfig::all_disabled()),
                ..Default::default()
            };
            for kind in ["claude", "pi", "vibe", "antigravity"] {
                let launch = prepare_host_agent_launch(
                    &host.client,
                    &HostAgentLaunchRequest {
                        machine: &host.machine,
                        remote_folder: &project_str,
                        remote_cwd: &project_str,
                        worktree_path: &worktree,
                        folder_name: "proj",
                        terminal_id: "11111111-2222-3333-4444-555555555555",
                        kind,
                        resume: false,
                        session_id: None,
                        require_exact_session: false,
                        expected_session_sha256: None,
                        prompt: None,
                        config: &config,
                        forward_keys: false,
                        secrets: None,
                        known_helpers: Some(ready.clone()),
                    },
                )
                .unwrap()
                .command;
                assert_eq!(launch.env["TEMPEST_CHANGE_REVIEW"], mode.key(), "{kind}");
                let line = &launch.command[2];
                // The directory of plugins the line names, which is quoted twice.
                let added = || {
                    let rest = line.split_once("--add-dir").expect("--add-dir").1;
                    let start = rest.find('/').unwrap();
                    let end = rest[start..].find('\'').unwrap();
                    std::path::PathBuf::from(&rest[start..start + end])
                };
                let skill = "plugins/tempest/skills/change-review/SKILL.md";
                match kind {
                    "claude" => assert_eq!(launch.mcp_active, on),
                    "pi" => assert_eq!(line.contains("/pi-change-review-"), on, "{line}"),
                    "vibe" => {
                        assert_eq!(launch.mcp_active, on);
                        assert_eq!(added().join(".vibe").join(skill).is_file(), on, "{line}");
                    }
                    // Where its directory cannot sort after the project's there is none.
                    _ if !launch.hooks_active => {}
                    _ => {
                        assert_eq!(launch.mcp_active, on);
                        assert_eq!(added().join(".agents").join(skill).is_file(), on, "{line}");
                    }
                }
            }
        }
        let written = std::fs::read_dir(&runtime).unwrap().filter_map(Result::ok);
        let review_extension = written
            .map(|entry| entry.path())
            .find(|path| path.to_string_lossy().contains("pi-change-review-"))
            .unwrap();
        // It runs the `tempest` of the host.
        let source = std::fs::read_to_string(review_extension).unwrap();
        let named = source.lines().find(|line| line.starts_with("const TEMPEST_BIN")).unwrap();
        let bin = std::path::Path::new(named.split('"').nth(1).unwrap());
        assert_eq!(
            bin.canonicalize().unwrap().to_string_lossy(),
            HostHelperPaths::from_home(&far_home_str).unwrap().tempest(),
            "{named}"
        );

        // 11. Wrong-version checksum-valid helper pair fails BEFORE overwriting
        //     the existing working binaries on the host.
        let bad_dir = tempfile::tempdir().unwrap();
        let bad_tempest = bad_dir.path().join("tempest");
        let bad_hook = bad_dir.path().join("tempest-hook");
        std::fs::write(&bad_tempest, "#!/bin/sh\necho 'tempest 0.0.1'\n").unwrap();
        std::fs::write(&bad_hook, "#!/bin/sh\necho 'tempest-hook 0.0.1'\n").unwrap();
        let bad_resolved = ResolvedHelpers {
            tempest: bad_tempest,
            tempest_hook: bad_hook,
            source: HelperSourceKind::LocalApp,
        };
        assert!(
            install_host_helpers(
                &host.client,
                &host.machine,
                &far_home_str,
                &bad_resolved,
                version
            )
            .is_err()
        );
        let still_ready = probe_host_helpers(&host.client, &host.machine, version).unwrap();
        assert!(
            still_ready.is_ready(),
            "wrong-version update clobbered working helpers: {still_ready:?}"
        );

        // 12. Second-move failure rolls back the first binary so working helpers stay intact.
        let bin_dir = far_home.join(".local/share/tempest/bin");
        let orig_tempest_contents = std::fs::read_to_string(bin_dir.join("tempest")).unwrap();
        std::fs::remove_file(bin_dir.join("tempest-hook")).unwrap();
        let blocker = bin_dir.join("tempest-hook");
        std::fs::create_dir_all(blocker.join("nonempty")).unwrap();
        let updated_dir = tempfile::tempdir().unwrap();
        let upd_tempest = updated_dir.path().join("tempest");
        let upd_hook = updated_dir.path().join("tempest-hook");
        std::fs::write(
            &upd_tempest,
            format!("#!/bin/sh\n# marker-new\necho 'tempest {version}'\n"),
        )
        .unwrap();
        std::fs::write(&upd_hook, format!("#!/bin/sh\necho 'tempest-hook {version}'\n")).unwrap();
        let upd_resolved = ResolvedHelpers {
            tempest: upd_tempest,
            tempest_hook: upd_hook,
            source: HelperSourceKind::LocalApp,
        };
        assert!(
            install_host_helpers(
                &host.client,
                &host.machine,
                &far_home_str,
                &upd_resolved,
                version
            )
            .is_err()
        );
        assert_eq!(
            std::fs::read_to_string(bin_dir.join("tempest")).unwrap(),
            orig_tempest_contents,
            "second-move failure must roll back tempest to its previous copy"
        );
        std::fs::remove_dir_all(&blocker).unwrap();
    }

    #[test]
    fn mismatched_or_truncated_stage_init_reply_is_rejected() {
        let expected = "/home/me/.local/share/tempest/bin/.staging-abc123";
        assert!(verify_stage_init_reply("box", expected, expected).is_ok());
        assert!(verify_stage_init_reply("box", expected, "/").is_err());
        assert!(verify_stage_init_reply("box", expected, "/home/me").is_err());
        assert!(verify_stage_init_reply("box", expected, "").is_err());
        assert!(
            verify_stage_init_reply("box", expected, "/home/me/.local/share/tempest/bin/.staging")
                .is_err()
        );
    }

    #[test]
    fn remote_restore_zero_disclosure_on_alias_rebind_legacy_refusal_and_exclusive_mode() {
        let Some(host) = test_support::ScratchHost::start("remrestore") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "Tester"]);
        git(&repo, &["config", "user.email", "t@example.com"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("notes.txt"), "one\ntwo\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "first"]);
        std::fs::write(repo.join("notes.txt"), "one\nSECRET_REMOTE_RESTORE_PAYLOAD_42\n").unwrap();

        let repo_str = repo.to_string_lossy().into_owned();
        let host_label = tempest_core::hosts::host_path(&host.machine, &repo_str).unwrap();
        let backups = tempfile::tempdir().unwrap();
        let remote_git = RemoteGit::new(host.client.clone(), &host.machine, &repo_str);
        let changes = GitChanges::on_host(&remote_git);

        // 1. Discard a modified hunk and a private `0600` untracked file on `far1`.
        let pre = changes.file_patch("notes.txt", None, false, false).unwrap();
        assert!(pre.source_machine_id.is_some(), "remote preview must carry immutable machine_id");
        // Missing `expected_machine_id` must fail closed BEFORE touching the network.
        let missing_id_err = changes
            .apply_hunk_action(&tempest_core::vcs::git_changes::HunkActionRequest {
                path: "notes.txt",
                old_path: None,
                staged: false,
                untracked: false,
                hunk_index: 0,
                selected_lines: None,
                action: tempest_core::vcs::git_patch::HunkAction::Discard,
                expected_fingerprint: &pre.fingerprint,
                backup_dir: Some(backups.path()),
                worktree_label: &host_label,
            })
            .unwrap_err();
        assert!(
            missing_id_err.to_string().contains("Missing verified SSH host identity"),
            "missing machine_id on remote discard must fail closed: {missing_id_err}"
        );
        let discard_mod = changes
            .apply_hunk_action_with_machine(
                &tempest_core::vcs::git_changes::HunkActionRequest {
                    path: "notes.txt",
                    old_path: None,
                    staged: false,
                    untracked: false,
                    hunk_index: 0,
                    selected_lines: None,
                    action: tempest_core::vcs::git_patch::HunkAction::Discard,
                    expected_fingerprint: &pre.fingerprint,
                    backup_dir: Some(backups.path()),
                    worktree_label: &host_label,
                },
                pre.source_machine_id.as_deref(),
            )
            .unwrap();
        let mod_backup = discard_mod.backup_path.unwrap();
        let mod_backup_text = std::fs::read_to_string(&mod_backup).unwrap();
        assert!(
            mod_backup_text.contains("# Machine-Id:"),
            "remote backup must record # Machine-Id: {mod_backup_text}"
        );

        let secret_file = repo.join("sub/secret.key");
        std::fs::create_dir_all(secret_file.parent().unwrap()).unwrap();
        std::fs::write(&secret_file, "PRIVATE_KEY_DATA\n").unwrap();
        std::fs::set_permissions(&secret_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let sec_patch = changes.file_patch("sub/secret.key", None, false, true).unwrap();
        let discard_sec = changes
            .apply_hunk_action_with_machine(
                &tempest_core::vcs::git_changes::HunkActionRequest {
                    path: "sub/secret.key",
                    old_path: None,
                    staged: false,
                    untracked: true,
                    hunk_index: 0,
                    selected_lines: None,
                    action: tempest_core::vcs::git_patch::HunkAction::Discard,
                    expected_fingerprint: &sec_patch.fingerprint,
                    backup_dir: Some(backups.path()),
                    worktree_label: &host_label,
                },
                sec_patch.source_machine_id.as_deref(),
            )
            .unwrap();
        let sec_backup = discard_sec.backup_path.unwrap();
        assert!(!secret_file.exists());

        // 2. Exclusive remote restore refuses to overwrite an existing file, and
        //    recreates missing parent dirs + succeeds with exact `0600` mode once clear.
        std::fs::create_dir_all(secret_file.parent().unwrap()).unwrap();
        std::fs::write(&secret_file, "DO_NOT_CLOBBER\n").unwrap();
        let exists_err = changes
            .restore_discard_backup_for_worktree(&sec_backup, Some(&host_label))
            .unwrap_err();
        assert!(
            matches!(exists_err, RestoreDiscardError::DoesNotApply { .. }),
            "expected DoesNotApply when competing file exists, got {exists_err:?}"
        );
        assert_eq!(std::fs::read_to_string(&secret_file).unwrap(), "DO_NOT_CLOBBER\n");
        std::fs::remove_dir_all(secret_file.parent().unwrap()).unwrap();
        let restored_sec =
            changes.restore_discard_backup_for_worktree(&sec_backup, Some(&host_label)).unwrap();
        assert_eq!(restored_sec.mode_restored, Some(0o600));
        assert_eq!(std::fs::read_to_string(&secret_file).unwrap(), "PRIVATE_KEY_DATA\n");
        assert_eq!(std::fs::metadata(&secret_file).unwrap().permissions().mode() & 0o777, 0o600);

        // 2b. Literal wildcard filename (`a*.txt`) alongside tracked `ab.txt`
        //     must NOT be rejected by remote `ls-files` pathspec globbing, and
        //     protected VCS metadata alias `.GIT/pwn` must be refused before any write.
        std::fs::write(repo.join("ab.txt"), "tracked\n").unwrap();
        git(&repo, &["add", "ab.txt"]);
        git(&repo, &["commit", "-q", "-m", "track ab"]);
        let wild_file = repo.join("a*.txt");
        std::fs::write(&wild_file, "WILDCARD_SECRET\n").unwrap();
        std::fs::set_permissions(&wild_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let wild_patch = changes.file_patch("a*.txt", None, false, true).unwrap();
        let wild_discard = changes
            .apply_hunk_action_with_machine(
                &tempest_core::vcs::git_changes::HunkActionRequest {
                    path: "a*.txt",
                    old_path: None,
                    staged: false,
                    untracked: true,
                    hunk_index: 0,
                    selected_lines: None,
                    action: tempest_core::vcs::git_patch::HunkAction::Discard,
                    expected_fingerprint: &wild_patch.fingerprint,
                    backup_dir: Some(backups.path()),
                    worktree_label: &host_label,
                },
                wild_patch.source_machine_id.as_deref(),
            )
            .unwrap();
        let wild_backup = wild_discard.backup_path.unwrap();
        assert!(!wild_file.exists());
        let wild_restored =
            changes.restore_discard_backup_for_worktree(&wild_backup, Some(&host_label)).unwrap();
        assert_eq!(wild_restored.mode_restored, Some(0o600));
        assert_eq!(std::fs::read_to_string(&wild_file).unwrap(), "WILDCARD_SECRET\n");
        std::fs::remove_file(&wild_file).unwrap();

        let far1_machine_id = host
            .client
            .machines()
            .unwrap()
            .into_iter()
            .find(|m| m.name == host.machine && m.is_connected())
            .unwrap()
            .id;
        let bad_remote_patch = format!(
            "# Worktree: {host_label}\n# Machine-Id: {far1_machine_id}\n# Original-Mode: 0600\n\
             diff --git a/.GIT/hooks/pwn b/.GIT/hooks/pwn\n\
             new file mode 100644\n\
             --- /dev/null\n\
             +++ b/.GIT/hooks/pwn\n\
             @@ -0,0 +1 @@\n\
             +evil\n"
        );
        let bad_remote_path = backups.path().join("1700000000010-badgit-deadbeef.patch");
        std::fs::write(&bad_remote_path, bad_remote_patch).unwrap();
        let bad_remote_err = changes
            .restore_discard_backup_for_worktree(&bad_remote_path, Some(&host_label))
            .unwrap_err();
        assert!(
            matches!(bad_remote_err, RestoreDiscardError::InvalidBackup(_)),
            "expected InvalidBackup for remote .GIT alias, got {bad_remote_err:?}"
        );
        assert!(!repo.join(".git/hooks/pwn").exists());

        // 2c. Group-accessible (`0640`) remote restore whose required GID differs
        //     from the staging GID and cannot be fchowned (e.g. root GID 0 when
        //     unprivileged) MUST fail closed without publishing the file!
        if unsafe { libc::geteuid() } != 0 {
            let unchownable_gid = if unsafe { libc::getegid() } == 0 { 1u32 } else { 0u32 };
            let bad_gid_patch = format!(
                "# Worktree: {host_label}\n# Machine-Id: {far1_machine_id}\n\
                 # Original-Mode: 0640\n# Original-Gid: {unchownable_gid}\n\
                 diff --git a/group_secret.env b/group_secret.env\n\
                 new file mode 100644\n\
                 --- /dev/null\n\
                 +++ b/group_secret.env\n\
                 @@ -0,0 +1 @@\n\
                 +GROUP_SECRET=1\n"
            );
            let bad_gid_path = backups.path().join("1700000000011-badgid-deadbeef.patch");
            std::fs::write(&bad_gid_path, bad_gid_patch).unwrap();
            let gid_err = changes
                .restore_discard_backup_for_worktree(&bad_gid_path, Some(&host_label))
                .unwrap_err();
            assert!(
                matches!(gid_err, RestoreDiscardError::Vcs(_)),
                "expected Vcs refusal for mismatched un-chownable remote group, got {gid_err:?}"
            );
            assert!(
                !repo.join("group_secret.env").exists(),
                "mismatched remote group must fail closed without publishing"
            );

            // Modes where group is MORE restricted than other (`0604`, `0646`)
            // and legacy backups missing `# Original-Gid:` when `group != other`
            // MUST also fail closed on the remote backend without publishing!
            for (label, mode_octal, fname, with_gid) in [
                ("remote 0604 mismatched gid", "0604", "rem_deny_group.env", Some(unchownable_gid)),
                ("remote 0646 mismatched gid", "0646", "rem_deny_gw.env", Some(unchownable_gid)),
                ("remote legacy 0604 missing gid", "0604", "rem_leg_0604.env", None),
                ("remote legacy 0640 missing gid", "0640", "rem_leg_0640.env", None),
            ] {
                let gid_hdr =
                    with_gid.map(|g| format!("# Original-Gid: {g}\n")).unwrap_or_default();
                let patch = format!(
                    "# Worktree: {host_label}\n# Machine-Id: {far1_machine_id}\n\
                     # Original-Mode: {mode_octal}\n{gid_hdr}\
                     diff --git a/{fname} b/{fname}\n\
                     new file mode 100644\n\
                     --- /dev/null\n\
                     +++ b/{fname}\n\
                     @@ -0,0 +1 @@\n\
                     +REMOTE_SENSITIVE=1\n"
                );
                let p = backups.path().join(format!("1700000000012-{fname}-deadbeef.patch"));
                std::fs::write(&p, patch).unwrap();
                let err =
                    changes.restore_discard_backup_for_worktree(&p, Some(&host_label)).unwrap_err();
                assert!(
                    matches!(err, RestoreDiscardError::Vcs(_)),
                    "{label} must fail closed, got {err:?}"
                );
                assert!(!repo.join(fname).exists(), "{label} must not publish the file");
            }

            // Remote discard of an untracked `0604` file must capture `# Original-Gid:`!
            let d0604_file = repo.join("rem_0604_discard.env");
            std::fs::write(&d0604_file, "REMOTE_0604=1\n").unwrap();
            std::fs::set_permissions(&d0604_file, std::fs::Permissions::from_mode(0o604)).unwrap();
            let d0604_pre = changes.file_patch("rem_0604_discard.env", None, false, true).unwrap();
            let d0604_res = changes
                .apply_hunk_action_with_machine(
                    &tempest_core::vcs::git_changes::HunkActionRequest {
                        path: "rem_0604_discard.env",
                        old_path: None,
                        staged: false,
                        untracked: true,
                        hunk_index: 0,
                        selected_lines: None,
                        action: tempest_core::vcs::git_patch::HunkAction::Discard,
                        expected_fingerprint: &d0604_pre.fingerprint,
                        backup_dir: Some(backups.path()),
                        worktree_label: &host_label,
                    },
                    d0604_pre.source_machine_id.as_deref(),
                )
                .unwrap();
            let d0604_raw = std::fs::read_to_string(d0604_res.backup_path.unwrap()).unwrap();
            assert!(
                d0604_raw.contains("# Original-Mode: 0604\n")
                    && d0604_raw.contains("# Original-Gid: "),
                "remote 0604 discard must record Original-Mode and Original-Gid: {d0604_raw}"
            );
        }

        // 3. Legacy remote backup missing `# Machine-Id:` fails closed BEFORE
        //    touching the network (0 wire bytes).
        let wire_sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wire_cb = wire_sent.clone();
        remote_git.set_restore_wire_observer(move |bytes| {
            wire_cb.fetch_add(bytes.len(), std::sync::atomic::Ordering::SeqCst);
        });
        let legacy_text: String = mod_backup_text
            .lines()
            .filter(|l| !l.starts_with("# Machine-Id:"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let legacy_path = backups.path().join("1700000000009-legacy.patch");
        std::fs::write(&legacy_path, legacy_text).unwrap();
        let legacy_err = changes
            .restore_discard_backup_for_worktree(&legacy_path, Some(&host_label))
            .unwrap_err();
        assert!(
            matches!(legacy_err, RestoreDiscardError::UnverifiedRemoteBackup),
            "expected UnverifiedRemoteBackup, got {legacy_err:?}"
        );
        assert_eq!(wire_sent.load(std::sync::atomic::Ordering::SeqCst), 0);

        // 4. Rebinding the SSH alias `box` to a second remote core (`far2`)
        //    BEFORE restore MUST return `MachineMismatch`, transmit ZERO patch
        //    bytes (plaintext or base64) to `far2`'s wire log, and leave files untouched!
        let far2_state = tempfile::Builder::new().prefix("hf2").tempdir_in("/tmp").unwrap();
        let far2_session = format!("t3-far2-remrestore-{}", std::process::id());
        let hc = tempest_hc::find_hc(&std::env::var("PATH").unwrap_or_default()).unwrap();
        let _far2_core = tempest_hc::ScratchCore::watch_far(
            &hc,
            &far2_session,
            far2_state.path(),
            &host.local_core,
        );
        let far2_wire_log = far2_state.path().join("far2_wire.log");
        let far2_link = far2_state.path().join("link.sh");
        std::fs::write(
            &far2_link,
            format!(
                "unset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\ntee -a {} | XDG_STATE_HOME={} HC_SOCKET={} sh -c \"$1\"\n",
                far2_wire_log.display(),
                far2_state.path().display(),
                tempest_hc::scratch_socket(far2_state.path(), &far2_session).display(),
            ),
        )
        .unwrap();
        let rebind_client = host.client.clone();
        let rebind_machine = host.machine.clone();
        let rebind_via = format!("sh {}", far2_link.display());
        let rebind_session = far2_session.clone();
        remote_git.set_before_remote_restore_hook(move || {
            rebind_client.remove_machine(&rebind_machine).unwrap();
            rebind_client
                .add_machine_via(&rebind_via, &rebind_machine, Some(&rebind_session))
                .unwrap();
            let dl = Instant::now() + Duration::from_secs(15);
            while !rebind_client
                .machines()
                .unwrap()
                .iter()
                .any(|m| m.name == rebind_machine && m.is_connected())
            {
                assert!(Instant::now() < dl, "far2 never connected");
                std::thread::sleep(Duration::from_millis(25));
            }
        });
        let mismatch_err = changes
            .restore_discard_backup_for_worktree(&mod_backup, Some(&host_label))
            .unwrap_err();
        assert!(
            matches!(mismatch_err, RestoreDiscardError::MachineMismatch),
            "expected MachineMismatch on alias rebind, got {mismatch_err:?}"
        );
        assert_eq!(wire_sent.load(std::sync::atomic::Ordering::SeqCst), 0);
        let far2_wire =
            String::from_utf8_lossy(&std::fs::read(&far2_wire_log).unwrap()).into_owned();
        let secret_b64 = base64_encode(b"SECRET_REMOTE_RESTORE_PAYLOAD_42");
        assert!(
            far2_wire.contains("tempest.restore-helper"),
            "positive control: far2 wire log should see helper launch"
        );
        assert!(
            !far2_wire.contains("SECRET_REMOTE_RESTORE_PAYLOAD_42")
                && !far2_wire.contains(&secret_b64),
            "rebound host wire stream must contain ZERO patch bytes!"
        );
        assert_eq!(std::fs::read_to_string(repo.join("notes.txt")).unwrap(), "one\ntwo\n");

        // 5. Alias rebind BEFORE discard (after `file_patch` loaded on `far1`)
        //    must fail closed without saving a backup or sending bytes to `far2`.
        //    And alias rebind MID-DISCARD (between Phase 1 READ and Phase 2 APPLY)
        //    must stamp `far1`'s `# Machine-Id:`, apply on `far1`, and send ZERO
        //    patch bytes to `far2`!
        let far1_via = format!("sh {}", host.far_state_dir().join("link.sh").display());
        let far1_sess = host.far_session_name().to_owned();
        let reconnect_far1 = || {
            host.client.remove_machine(&host.machine).unwrap();
            host.client.add_machine_via(&far1_via, &host.machine, Some(&far1_sess)).unwrap();
            let dl = Instant::now() + Duration::from_secs(15);
            while !host
                .client
                .machines()
                .unwrap()
                .iter()
                .any(|m| m.name == host.machine && m.is_connected())
            {
                assert!(Instant::now() < dl, "far1 never reconnected");
                std::thread::sleep(Duration::from_millis(25));
            }
        };
        reconnect_far1();
        remote_git.clear_test_hooks();
        std::fs::write(repo.join("notes.txt"), "one\nDISCARD_REBIND_SECRET_99\n").unwrap();
        let discard_preview = changes.file_patch("notes.txt", None, false, false).unwrap();
        let mid_backups = tempfile::tempdir().unwrap();

        // 5a. Rebind BEFORE discard -> refused, 0 backups saved, 0 secret bytes to far2.
        let rc_a = host.client.clone();
        let rm_a = host.machine.clone();
        let rv_a = format!("sh {}", far2_link.display());
        let rs_a = far2_session.clone();
        remote_git.set_before_remote_discard_hook(move || {
            rc_a.remove_machine(&rm_a).unwrap();
            rc_a.add_machine_via(&rv_a, &rm_a, Some(&rs_a)).unwrap();
            let dl = Instant::now() + Duration::from_secs(15);
            while !rc_a.machines().unwrap().iter().any(|m| m.name == rm_a && m.is_connected()) {
                assert!(Instant::now() < dl, "far2 never connected in pre-discard rebind");
                std::thread::sleep(Duration::from_millis(25));
            }
        });
        let pre_rebind_err = changes
            .apply_hunk_action_with_machine(
                &tempest_core::vcs::git_changes::HunkActionRequest {
                    path: "notes.txt",
                    old_path: None,
                    staged: false,
                    untracked: false,
                    hunk_index: 0,
                    selected_lines: None,
                    action: tempest_core::vcs::git_patch::HunkAction::Discard,
                    expected_fingerprint: &discard_preview.fingerprint,
                    backup_dir: Some(mid_backups.path()),
                    worktree_label: &host_label,
                },
                discard_preview.source_machine_id.as_deref(),
            )
            .unwrap_err();
        assert!(
            pre_rebind_err.to_string().contains("changed"),
            "expected host-changed refusal on pre-discard rebind, got: {pre_rebind_err}"
        );
        assert_eq!(std::fs::read_dir(mid_backups.path()).unwrap().count(), 0);
        assert_eq!(
            std::fs::read_to_string(repo.join("notes.txt")).unwrap(),
            "one\nDISCARD_REBIND_SECRET_99\n"
        );

        // 5b. Rebind MID-DISCARD (between READ on far1 and APPLY): removing the
        //     machine severs the bound stream to `far1` so Phase 2 fails closed
        //     WITHOUT ever crossing to `far2`, the retained local backup MUST
        //     carry `far1`'s `# Machine-Id:` (never `far2`'s), and `far2`'s
        //     wire log contains ZERO bytes of `DISCARD_REBIND_SECRET_99`!
        reconnect_far1();
        remote_git.clear_test_hooks();
        let rc_b = host.client.clone();
        let rm_b = host.machine.clone();
        let rv_b = format!("sh {}", far2_link.display());
        let rs_b = far2_session.clone();
        remote_git.set_before_remote_discard_apply_hook(move || {
            rc_b.remove_machine(&rm_b).unwrap();
            rc_b.add_machine_via(&rv_b, &rm_b, Some(&rs_b)).unwrap();
            let dl = Instant::now() + Duration::from_secs(15);
            while !rc_b.machines().unwrap().iter().any(|m| m.name == rm_b && m.is_connected()) {
                assert!(Instant::now() < dl, "far2 never connected in mid-discard rebind");
                std::thread::sleep(Duration::from_millis(25));
            }
        });
        let mid_err = changes
            .apply_hunk_action_with_machine(
                &tempest_core::vcs::git_changes::HunkActionRequest {
                    path: "notes.txt",
                    old_path: None,
                    staged: false,
                    untracked: false,
                    hunk_index: 0,
                    selected_lines: None,
                    action: tempest_core::vcs::git_patch::HunkAction::Discard,
                    expected_fingerprint: &discard_preview.fingerprint,
                    backup_dir: Some(mid_backups.path()),
                    worktree_label: &host_label,
                },
                discard_preview.source_machine_id.as_deref(),
            )
            .unwrap_err();
        assert!(
            mid_err.to_string().contains("backup kept at"),
            "mid-discard disconnect must fail closed and retain backup: {mid_err}"
        );
        let retained: Vec<_> = std::fs::read_dir(mid_backups.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .collect();
        assert_eq!(retained.len(), 1, "expected 1 retained backup");
        let mid_backup_text = std::fs::read_to_string(&retained[0]).unwrap();
        assert!(
            mid_backup_text.contains(&format!("# Machine-Id: {far1_machine_id}")),
            "mid-discard rebind backup MUST keep far1's Machine-Id ({far1_machine_id}): {mid_backup_text}"
        );
        let far2_wire_after =
            String::from_utf8_lossy(&std::fs::read(&far2_wire_log).unwrap()).into_owned();
        let mid_secret_b64 = base64_encode(b"DISCARD_REBIND_SECRET_99");
        assert!(
            !far2_wire_after.contains("DISCARD_REBIND_SECRET_99")
                && !far2_wire_after.contains(&mid_secret_b64),
            "mid-discard rebind must send ZERO patch bytes to replacement host far2!"
        );

        // 5c. Missing/failed machine-ID lookup + matching-diff alias replacement
        //     (`far2` sees the exact same `repo/notes.txt` diff!) MUST fail closed
        //     BEFORE READ, `file_patch` MUST fail closed when the machine cannot be
        //     resolved, and `rebind_client` MUST NOT authorize discarding an old
        //     `far1` preview against `far2`.
        remote_git.clear_test_hooks();
        let no_id_backups = tempfile::tempdir().unwrap();
        // Currently connected to `far2`, which has the exact same matching diff
        // in `repo/notes.txt` as `discard_preview`.
        let missing_id_err = changes
            .apply_hunk_action_with_machine(
                &tempest_core::vcs::git_changes::HunkActionRequest {
                    path: "notes.txt",
                    old_path: None,
                    staged: false,
                    untracked: false,
                    hunk_index: 0,
                    selected_lines: None,
                    action: tempest_core::vcs::git_patch::HunkAction::Discard,
                    expected_fingerprint: &discard_preview.fingerprint,
                    backup_dir: Some(no_id_backups.path()),
                    worktree_label: &host_label,
                },
                None,
            )
            .unwrap_err();
        assert!(
            missing_id_err.to_string().contains("verified SSH host identity"),
            "missing expected_machine_id must fail closed before READ: {missing_id_err}"
        );
        assert_eq!(std::fs::read_dir(no_id_backups.path()).unwrap().count(), 0);
        assert_eq!(
            std::fs::read_to_string(repo.join("notes.txt")).unwrap(),
            "one\nDISCARD_REBIND_SECRET_99\n"
        );

        // `rebind_client` does NOT drop the immutable machine ID on `discard_preview`,
        // so discarding that old preview against matching-diff `far2` still refuses.
        remote_git.rebind_client(host.client.clone());
        let after_rebind_err = changes
            .apply_hunk_action_with_machine(
                &tempest_core::vcs::git_changes::HunkActionRequest {
                    path: "notes.txt",
                    old_path: None,
                    staged: false,
                    untracked: false,
                    hunk_index: 0,
                    selected_lines: None,
                    action: tempest_core::vcs::git_patch::HunkAction::Discard,
                    expected_fingerprint: &discard_preview.fingerprint,
                    backup_dir: Some(no_id_backups.path()),
                    worktree_label: &host_label,
                },
                discard_preview.source_machine_id.as_deref(),
            )
            .unwrap_err();
        assert!(
            after_rebind_err.to_string().contains("changed"),
            "old far1 preview must fail closed after rebind_client onto matching-diff far2: {after_rebind_err}"
        );
        assert_eq!(std::fs::read_dir(no_id_backups.path()).unwrap().count(), 0);
        assert_eq!(
            std::fs::read_to_string(repo.join("notes.txt")).unwrap(),
            "one\nDISCARD_REBIND_SECRET_99\n"
        );

        // 5d. Bound single-session remote discard preview for an untracked CRLF
        //     file: normal preview computes hashes on the same core and stamps
        //     `source_machine_id == far1_machine_id`; rebinding `box` from `far1`
        //     to `far2` RIGHT BETWEEN reading the file and running `git hash-object`
        //     MUST transmit ZERO file bytes to `far2`!
        reconnect_far1();
        remote_git.clear_test_hooks();
        let crlf_secret = "line1\r\nCRLF_PREVIEW_SECRET_77\r\n";
        std::fs::write(repo.join("crlf_secret.txt"), crlf_secret).unwrap();
        let crlf_preview = changes.file_patch("crlf_secret.txt", None, false, true).unwrap();
        assert_eq!(
            crlf_preview.source_machine_id.as_deref(),
            Some(far1_machine_id.as_str()),
            "bound remote preview must stamp source_machine_id from the session core"
        );
        let rc_p = host.client.clone();
        let rm_p = host.machine.clone();
        let rv_p = format!("sh {}", far2_link.display());
        let rs_p = far2_session.clone();
        remote_git.set_before_remote_preview_hash_hook(move || {
            rc_p.remove_machine(&rm_p).unwrap();
            rc_p.add_machine_via(&rv_p, &rm_p, Some(&rs_p)).unwrap();
            let dl = Instant::now() + Duration::from_secs(15);
            while !rc_p.machines().unwrap().iter().any(|m| m.name == rm_p && m.is_connected()) {
                assert!(Instant::now() < dl, "far2 never connected in preview hash hook");
                std::thread::sleep(Duration::from_millis(25));
            }
        });
        let mid_preview_err = changes.file_patch("crlf_secret.txt", None, false, true).unwrap_err();
        remote_git.clear_test_hooks();
        assert!(
            !mid_preview_err.0.is_empty(),
            "rebind between file read and hash-object must fail closed cleanly"
        );
        let far2_wire_preview =
            String::from_utf8_lossy(&std::fs::read(&far2_wire_log).unwrap()).into_owned();
        let crlf_secret_b64 = base64_encode(b"CRLF_PREVIEW_SECRET_77");
        let crlf_full_b64 = base64_encode(crlf_secret.as_bytes());
        assert!(
            !far2_wire_preview.contains("CRLF_PREVIEW_SECRET_77")
                && !far2_wire_preview.contains(&crlf_secret_b64)
                && !far2_wire_preview.contains(&crlf_full_b64),
            "rebind between untracked file read and hash-object must send ZERO file bytes to far2!"
        );

        // When the machine is absent/unresolvable, `file_patch` fails closed
        // instead of returning an unpinned preview (`source_machine_id: None`).
        host.client.remove_machine(&host.machine).unwrap();
        let failed_pin_err = changes.file_patch("notes.txt", None, false, false).unwrap_err();
        assert!(
            failed_pin_err.0.contains("verify SSH host identity"),
            "failed machine-ID lookup must fail closed on preview: {failed_pin_err:?}"
        );
    }

    #[test]
    fn remote_external_formatter_and_editorconfig_work_on_host() {
        use std::os::unix::fs::PermissionsExt as _;
        use tempest_core::editorconfig::IndentStyle;
        use tempest_core::formatters::{FormatContext, FormatResult, format_with_host};

        let Some(host) = test_support::ScratchHost::start("fmt") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().canonicalize().unwrap();
        let src = wt.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(wt.join("node_modules/.bin")).unwrap();

        // Nested `.editorconfig` files on the host.
        std::fs::write(
            wt.join(".editorconfig"),
            "root = true\n[*]\nindent_style = space\nindent_size = 2\ntrim_trailing_whitespace = true\ninsert_final_newline = true\n",
        )
        .unwrap();
        std::fs::write(src.join(".editorconfig"), "[*.sh]\nindent_size = 3\n").unwrap();

        // Prettier config + project-local stand-in prettier binary on the host.
        std::fs::write(wt.join(".prettierrc"), "{}\n").unwrap();
        let fake_prettier = wt.join("node_modules/.bin/prettier");
        std::fs::write(
            &fake_prettier,
            "#!/bin/sh\n\
             if [ \"$1\" != \"--stdin-filepath\" ] || [ -z \"$2\" ]; then\n\
               echo \"bad args: $*\" >&2\n\
               exit 2\n\
             fi\n\
             body=$(cat)\n\
             if [ \"$body\" = \"BROKEN\" ]; then\n\
               echo \"syntax error on line 1\" >&2\n\
               exit 1\n\
             fi\n\
             printf '%s' \"$body\" | tr 'a-z' 'A-Z'\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_prettier, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Stand-in `shfmt` in a separate host bin dir to test `extra_path` + `.editorconfig` indent.
        let extra_bin = dir.path().canonicalize().unwrap().join("extra-bin");
        std::fs::create_dir_all(&extra_bin).unwrap();
        let fake_shfmt = extra_bin.join("shfmt");
        std::fs::write(&fake_shfmt, "#!/bin/sh\nprintf '#args:%s\\n' \"$*\"\ncat\n").unwrap();
        std::fs::set_permissions(&fake_shfmt, std::fs::Permissions::from_mode(0o755)).unwrap();

        let ts_file = src.join("app.ts");
        let sh_file = src.join("run.sh");
        std::fs::write(&ts_file, "const x = 1;\n").unwrap();
        std::fs::write(&sh_file, "echo hi\n").unwrap();

        let host_fs = HostFs::new(host.client.clone(), host.machine.clone());
        let wt_str = wt.to_string_lossy().into_owned();
        let ts_str = ts_file.to_string_lossy().into_owned();
        let sh_str = sh_file.to_string_lossy().into_owned();

        // 1. Prettier runs on the host via `node_modules/.bin/prettier`.
        let env = host_fs.probe_format_env(&ts_str, &wt_str, "typescript", None).unwrap();
        let style = env.editorconfig(&ts_str, &wt_str);
        assert_eq!(style.indent_style, Some(IndentStyle::Space));
        assert_eq!(style.indent_size, Some(2));
        assert_eq!(style.trim_trailing_whitespace, Some(true));
        assert_eq!(style.insert_final_newline, Some(true));

        let ctx = FormatContext {
            file_path: &ts_str,
            worktree_path: Some(&wt_str),
            language_id: "typescript",
            content: "const x = 1;\n",
            tab_size: 2,
            insert_spaces: true,
        };
        let outcome = format_with_host(&env, &ctx, None, Duration::from_secs(5));
        assert_eq!(outcome.formatter, Some("Prettier"));
        assert_eq!(outcome.result, FormatResult::FullText("CONST X = 1;".to_owned()));

        // Already-formatted text returns Noop.
        let noop_ctx = FormatContext { content: "CONST X = 1;", ..ctx };
        let noop = format_with_host(&env, &noop_ctx, None, Duration::from_secs(5));
        assert_eq!(noop.result, FormatResult::Noop);

        // Non-zero exit surfaces stderr first line.
        let err_ctx = FormatContext { content: "BROKEN", ..ctx };
        let err = format_with_host(&env, &err_ctx, None, Duration::from_secs(5));
        assert_eq!(
            err.result,
            FormatResult::Error("Prettier failed: syntax error on line 1".into())
        );

        // 2. `shfmt` receives `-i 3` from the nested `src/.editorconfig`.
        let sh_env = host_fs
            .probe_format_env(&sh_str, &wt_str, "shell", Some(&extra_bin.to_string_lossy()))
            .unwrap();
        let sh_style = sh_env.editorconfig(&sh_str, &wt_str);
        assert_eq!(sh_style.indent_size, Some(3));
        let sh_ctx = FormatContext {
            file_path: &sh_str,
            worktree_path: Some(&wt_str),
            language_id: "shell",
            content: "echo hi\n",
            tab_size: sh_style.indent_size.unwrap(),
            insert_spaces: true,
        };
        let sh_out = format_with_host(&sh_env, &sh_ctx, Some("shfmt"), Duration::from_secs(5));
        assert_eq!(sh_out.formatter, Some("shfmt"));
        assert_eq!(sh_out.result, FormatResult::FullText("#args:-i 3\necho hi\n".to_owned()));

        // 3. `canonicalize_paths` resolves existing files, symlinks, and missing files.
        let link = wt.join("alias.ts");
        std::os::unix::fs::symlink(&ts_file, &link).unwrap();
        let (canon_root, resolved) = host_fs
            .canonicalize_paths(
                &wt_str,
                &[
                    ts_str.clone(),
                    link.to_string_lossy().into_owned(),
                    wt.join("missing.ts").to_string_lossy().into_owned(),
                ],
            )
            .unwrap();
        assert_eq!(canon_root, wt_str);
        assert_eq!(resolved, vec![Some(ts_str.clone()), Some(ts_str), None]);
    }

    #[test]
    fn remote_formatter_handles_tab_paths_and_blocks_alias_rebind() {
        use std::os::unix::fs::PermissionsExt as _;
        use tempest_core::formatters::{FormatContext, FormatResult, format_with_host};

        let Some(host) = test_support::ScratchHost::start("fmt-pin") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let wt = root.join("proj\tdir");
        std::fs::create_dir_all(&wt).unwrap();
        let extra_bin = root.join("bin\tdir");
        std::fs::create_dir_all(&extra_bin).unwrap();
        let fake_shfmt = extra_bin.join("shfmt");
        std::fs::write(&fake_shfmt, "#!/bin/sh\ntr 'a-z' 'A-Z'\n").unwrap();
        std::fs::set_permissions(&fake_shfmt, std::fs::Permissions::from_mode(0o755)).unwrap();

        let sh_file = wt.join("run.sh");
        std::fs::write(&sh_file, "echo hi\n").unwrap();

        let host_fs = HostFs::new(host.client.clone(), host.machine.clone());
        let wt_str = wt.to_string_lossy().into_owned();
        let sh_str = sh_file.to_string_lossy().into_owned();
        let env = host_fs
            .probe_format_env(&sh_str, &wt_str, "shell", Some(&extra_bin.to_string_lossy()))
            .unwrap();

        let ctx = FormatContext {
            file_path: &sh_str,
            worktree_path: Some(&wt_str),
            language_id: "shell",
            content: "echo hi\n",
            tab_size: 2,
            insert_spaces: true,
        };
        let ok = format_with_host(&env, &ctx, Some("shfmt"), Duration::from_secs(5));
        assert_eq!(ok.result, FormatResult::FullText("ECHO HI\n".to_owned()));

        // Removing/replacing the host alias after probing must abort before running.
        host.client.remove_machine(&host.machine).unwrap();
        let blocked = format_with_host(&env, &ctx, Some("shfmt"), Duration::from_secs(5));
        match blocked.result {
            FormatResult::Error(msg) => {
                assert!(
                    msg.contains("changed or disconnected"),
                    "expected host-identity error, got: {msg}"
                );
            }
            other => panic!("expected error after alias removal, got: {other:?}"),
        }
    }

    #[test]
    fn remote_workspace_edits_enforce_containment_rollback_and_identity() {
        use std::os::unix::fs::PermissionsExt as _;

        let Some(host) = test_support::ScratchHost::start("ws-edit") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let wt = root.join("wt");
        let sub = wt.join("src");
        let outside = root.join("outside.txt");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(&outside, "secret outside\n").unwrap();

        let a = sub.join("a.rs");
        let b = sub.join("b.rs");
        std::fs::write(&a, "let old = 1;\n").unwrap();
        std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o750)).unwrap();
        std::fs::write(&b, "let old = 2;\n").unwrap();

        // Symlink inside worktree pointing outside.
        let escape_link = sub.join("escape.rs");
        std::os::unix::fs::symlink(&outside, &escape_link).unwrap();

        let host_fs = HostFs::new(host.client.clone(), host.machine.clone());
        let pinned = host_fs.pin_identity().unwrap();
        let wt_str = wt.to_string_lossy().into_owned();

        // 1. Contained read refuses symlink escape.
        assert_eq!(pinned.read_contained_text(&wt_str, "src/a.rs").unwrap(), "let old = 1;\n");
        let sym_read_err = pinned.read_contained_text(&wt_str, "src/escape.rs").unwrap_err();
        assert!(sym_read_err.contains("symbolic link"), "unexpected error: {sym_read_err}");

        // 2. Apply refuses symlink escape without touching outside or earlier files.
        let escape_err = pinned
            .apply_workspace_edits(
                &wt_str,
                &[
                    RemoteWorkspaceEditFile {
                        rel_path: "src/a.rs".to_owned(),
                        before: "let old = 1;\n".to_owned(),
                        after: "let new = 1;\n".to_owned(),
                    },
                    RemoteWorkspaceEditFile {
                        rel_path: "src/escape.rs".to_owned(),
                        before: "secret outside\n".to_owned(),
                        after: "pwned\n".to_owned(),
                    },
                ],
            )
            .unwrap_err();
        assert!(escape_err.left_changed.is_empty(), "{escape_err:?}");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "let old = 1;\n");
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "secret outside\n");

        // 3. Apply refuses stale `before` on second file without mutating first file.
        let stale_err = pinned
            .apply_workspace_edits(
                &wt_str,
                &[
                    RemoteWorkspaceEditFile {
                        rel_path: "src/a.rs".to_owned(),
                        before: "let old = 1;\n".to_owned(),
                        after: "let new = 1;\n".to_owned(),
                    },
                    RemoteWorkspaceEditFile {
                        rel_path: "src/b.rs".to_owned(),
                        before: "wrong contents\n".to_owned(),
                        after: "let new = 2;\n".to_owned(),
                    },
                ],
            )
            .unwrap_err();
        assert!(stale_err.why.contains("changed on disk"), "{stale_err:?}");
        assert!(stale_err.left_changed.is_empty(), "{stale_err:?}");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "let old = 1;\n");

        // 4. Atomic multi-file apply preserves file mode and restore reverts cleanly.
        let edits = vec![
            RemoteWorkspaceEditFile {
                rel_path: "src/a.rs".to_owned(),
                before: "let old = 1;\n".to_owned(),
                after: "let new = 1;\n".to_owned(),
            },
            RemoteWorkspaceEditFile {
                rel_path: "src/b.rs".to_owned(),
                before: "let old = 2;\n".to_owned(),
                after: "let new = 2;\n".to_owned(),
            },
        ];
        pinned.apply_workspace_edits(&wt_str, &edits).unwrap();
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "let new = 1;\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "let new = 2;\n");
        assert_eq!(std::fs::metadata(&a).unwrap().permissions().mode() & 0o777, 0o750);

        let un_restored = pinned.restore_workspace_edits(&wt_str, &edits);
        assert!(un_restored.is_empty(), "expected clean restore: {un_restored:?}");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "let old = 1;\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "let old = 2;\n");

        // 5. Removing host alias aborts apply with empty `left_changed` and marks
        //    all paths in `left_changed` on restore.
        host.client.remove_machine(&host.machine).unwrap();
        let rebind_err = pinned.apply_workspace_edits(&wt_str, &edits).unwrap_err();
        assert!(rebind_err.why.contains("changed or disconnected"), "{rebind_err:?}");
        assert!(rebind_err.left_changed.is_empty());
        let restore_left = pinned.restore_workspace_edits(&wt_str, &edits);
        assert_eq!(restore_left, vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()]);
    }

    #[test]
    fn resolve_file_link_expands_tilde_follows_symlinks_skips_deleted_index_and_reports_errors() {
        use tempest_core::file_links::{FileRef, ResolvedFile};

        let Some(host) = test_support::ScratchHost::start("file-link") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let wt = root.join("repo");
        let shared = root.join("shared");
        std::fs::create_dir_all(wt.join("src")).unwrap();
        std::fs::create_dir_all(shared.join("manual")).unwrap();
        let live = wt.join("src/live.rs");
        let deleted = wt.join("src/deleted.rs");
        std::fs::write(&live, "pub fn live() {}\n").unwrap();
        std::fs::write(&deleted, "pub fn gone() {}\n").unwrap();
        std::fs::write(wt.join("notes.md"), "repo notes\n").unwrap();
        let shared_notes = shared.join("notes.md");
        std::fs::write(&shared_notes, "shared notes\n").unwrap();
        std::os::unix::fs::symlink(shared.join("manual"), wt.join("docs")).unwrap();

        // Initialize git index and delete `src/deleted.rs` from disk without staging removal
        // so `git ls-files --cached` still lists `src/deleted.rs`.
        let git_ok = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&wt)
            .status()
            .is_ok_and(|s| s.success());
        if git_ok {
            let _ = std::process::Command::new("git")
                .args(["add", "src/live.rs", "src/deleted.rs"])
                .current_dir(&wt)
                .status();
        }
        std::fs::remove_file(&deleted).unwrap();

        let host_fs = HostFs::new(host.client.clone(), host.machine.clone());
        let wt_str = wt.to_string_lossy().into_owned();

        // 1. Directory symlink + `..` resolves to `shared/notes.md`, not `repo/notes.md`.
        assert_eq!(
            host_fs.resolve_file_link(&FileRef::new("docs/../notes.md", None), None, &wt_str),
            ResolvedFile::Found(
                hosts::host_path(&host.machine, &shared_notes.to_string_lossy()).unwrap()
            )
        );

        // 2. `~/` tilde stripping works in POSIX `/bin/sh` (`${p#"~/"}`).
        if let Ok(home) = std::env::var("HOME") {
            let home_path = std::path::Path::new(&home);
            if let Ok(rel_to_home) = live.strip_prefix(home_path) {
                let tilde_ref = format!("~/{}", rel_to_home.to_string_lossy());
                assert_eq!(
                    host_fs.resolve_file_link(&FileRef::new(&tilde_ref, None), None, &wt_str),
                    ResolvedFile::Found(
                        hosts::host_path(&host.machine, &live.to_string_lossy()).unwrap()
                    )
                );
            }
        }
        // Directly verify the POSIX `/bin/sh` `${p#"~/"}` expansion against a scratch HOME.
        let fake_home = root.join("fake_home");
        std::fs::create_dir_all(fake_home.join("notes")).unwrap();
        let todo = fake_home.join("notes/todo.md");
        std::fs::write(&todo, "ok\n").unwrap();
        let sh_out = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "p=\"$1\"; case \"$p\" in \"~/\"*) p=\"$HOME/${p#\"~/\"}\" ;; esac; [ -f \"$p\" ] && printf '%s' \"$p\"",
                "sh",
                "~/notes/todo.md",
            ])
            .env("HOME", &fake_home)
            .output()
            .unwrap();
        assert!(sh_out.status.success());
        assert_eq!(String::from_utf8_lossy(&sh_out.stdout), todo.to_string_lossy());

        // 3. Bare basename finds existing `live.rs`, while deleted tracked `deleted.rs`
        //    returns `NotFound` rather than `Found`.
        assert_eq!(
            host_fs.resolve_file_link(&FileRef::new("live.rs", None), None, &wt_str),
            ResolvedFile::Found(hosts::host_path(&host.machine, &live.to_string_lossy()).unwrap())
        );
        assert_eq!(
            host_fs.resolve_file_link(&FileRef::new("deleted.rs", None), None, &wt_str),
            ResolvedFile::NotFound("deleted.rs".into())
        );

        // 4. Disconnected/removed machine reports `ResolvedFile::Error`, not `NotFound`.
        host.client.remove_machine(&host.machine).unwrap();
        assert!(matches!(
            host_fs.resolve_file_link(&FileRef::new("src/live.rs", None), None, &wt_str),
            ResolvedFile::Error(_)
        ));
    }
}
