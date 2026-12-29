//! Local-only Unix domain socket server (`browser.sock`, `0600`) bridging
//! `tempest mcp` / `tempest browser` requests to `AppView`.
//!
//! Approved narrow exception in `PLAN.md` Phase 4: carries browser automation
//! requests only, never terminal or general app control. Runs strictly off the main
//! thread and forwards parsed requests over an async channel.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
use futures::channel::oneshot;
use tempest_core::browser::protocol::{
    BrowserCaller, BrowserError, BrowserRequest, MAX_RPC_LINE_BYTES, RpcRequest, RpcResponse,
};

const MAX_CONCURRENT_REQUESTS: usize = 32;
const REQUEST_READ_DEADLINE: Duration = Duration::from_secs(10);

/// Transport-verified caller identity for a browser RPC relayed from a remote
/// SSH host terminal over `herdr-core` (`labels::BROWSER_RPC` + `doc.get`).
/// Never constructible from `browser.sock` (which always sets `None`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteBrowserCaller {
    pub machine: String,
    pub worktree: String,
    pub terminal_id: String,
    pub agent_id: Option<String>,
    pub agent_label: String,
}

/// One validated browser RPC forwarded from `browser.sock` (or relayed over
/// `herdr-core` from an SSH host terminal) into `AppView`.
pub struct IncomingBrowserRpc {
    pub caller: BrowserCaller,
    /// Pre-canonicalized caller path (`worktree_path` or `cwd`), resolved off the
    /// main thread so `AppView` never performs blocking `canonicalize` on the GUI thread.
    pub caller_canon_path: Option<PathBuf>,
    /// Kernel-verified process ancestry `[peer_pid, ppid, ...]` (computed off main thread).
    pub peer_ancestry: Vec<u32>,
    /// Set ONLY by `AppCore` when an RPC arrived from a verified remote SSH host
    /// terminal over `herdr-core`.
    pub remote_identity: Option<RemoteBrowserCaller>,
    pub request: BrowserRequest,
    pub reply: oneshot::Sender<Result<serde_json::Value, BrowserError>>,
    /// Set to `true` if the client disconnects before the reply is sent.
    pub cancelled: Arc<AtomicBool>,
}

/// Handle owning the background listener thread and the bound `browser.sock` path.
pub struct BrowserServer {
    shutdown: Arc<AtomicBool>,
    #[cfg(any(test, feature = "test-support"))]
    worker: Option<std::thread::JoinHandle<()>>,
}

impl BrowserServer {
    /// Bind `socket_path` (`0600`) and spawn the background accept thread.
    /// Returns the server handle and the receiver `AppView` consumes.
    pub fn start(
        socket_path: PathBuf,
    ) -> std::io::Result<(Self, UnboundedReceiver<IncomingBrowserRpc>)> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
            use std::os::unix::net::{UnixListener, UnixStream};

            if let Some(parent) = socket_path.parent() {
                ensure_private_parent(parent)?;
            }

            let _lock = acquire_socket_lock(&socket_path)?;

            if let Ok(meta) = std::fs::symlink_metadata(&socket_path) {
                if !meta.file_type().is_socket() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!(
                            "Refusing to overwrite non-socket path at {}",
                            socket_path.display()
                        ),
                    ));
                }
                // SAFETY: `geteuid()` has no invariants.
                let uid = unsafe { libc::geteuid() };
                if meta.uid() != uid {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!(
                            "Existing socket at {} is not owned by current user",
                            socket_path.display()
                        ),
                    ));
                }
                // Probe before unlinking so a second Tempest instance never clobbers a live socket.
                match UnixStream::connect(&socket_path) {
                    Ok(_) => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::AddrInUse,
                            format!("browser.sock already active at {}", socket_path.display()),
                        ));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::ConnectionRefused => {
                        std::fs::remove_file(&socket_path)?;
                    }
                    Err(err) => {
                        return Err(std::io::Error::new(
                            err.kind(),
                            format!(
                                "Could not verify whether {} is stale: {err}",
                                socket_path.display()
                            ),
                        ));
                    }
                }
            }

            let listener = UnixListener::bind(&socket_path)?;
            std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;
            let bound_meta = std::fs::symlink_metadata(&socket_path)?;
            let bound_id = (bound_meta.dev(), bound_meta.ino());
            listener.set_nonblocking(true)?;

            let (tx, rx) = mpsc::unbounded();
            let shutdown = Arc::new(AtomicBool::new(false));
            let shutdown_bg = shutdown.clone();
            let in_flight = Arc::new(AtomicUsize::new(0));
            let cleanup_path = socket_path;

            let _handle = std::thread::Builder::new().name("tempest-browser-sock".into()).spawn(
                move || {
                    accept_loop(listener, tx, shutdown_bg, in_flight);
                    // Perform locked, inode-verified socket cleanup strictly on this
                    // background worker thread so `Drop` never blocks the GUI thread.
                    if let Ok(_lock) = acquire_socket_lock(&cleanup_path)
                        && let Ok(meta) = std::fs::symlink_metadata(&cleanup_path)
                        && meta.file_type().is_socket()
                        && (meta.dev(), meta.ino()) == bound_id
                    {
                        let _ = std::fs::remove_file(&cleanup_path);
                    }
                },
            )?;

            Ok((
                Self {
                    shutdown,
                    #[cfg(any(test, feature = "test-support"))]
                    worker: Some(_handle),
                },
                rx,
            ))
        }

        #[cfg(not(unix))]
        {
            let _ = socket_path;
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "browser.sock requires Unix domain sockets",
            ))
        }
    }
}

impl Drop for BrowserServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        #[cfg(any(test, feature = "test-support"))]
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(unix)]
struct SocketLock(std::fs::File);

#[cfg(unix)]
impl Drop for SocketLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: unlocking a valid open lock file descriptor.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(unix)]
fn acquire_socket_lock(socket_path: &Path) -> std::io::Result<SocketLock> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let mut lock_os = socket_path.as_os_str().to_os_string();
    lock_os.push(".lock");
    let lock_path = PathBuf::from(lock_os);
    if let Ok(meta) = std::fs::symlink_metadata(&lock_path)
        && meta.file_type().is_symlink()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Refusing symlink lock file at {}", lock_path.display()),
        ));
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock_path)?;
    // SAFETY: `geteuid()` has no invariants.
    let uid = unsafe { libc::geteuid() };
    let meta = file.metadata()?;
    if meta.uid() != uid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("Lock file {} is not owned by current user", lock_path.display()),
        ));
    }
    // SAFETY: exclusive advisory lock on a valid open file descriptor.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(SocketLock(file))
}

#[cfg(unix)]
fn ensure_private_parent(parent: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    std::fs::create_dir_all(parent)?;
    let meta = std::fs::symlink_metadata(parent)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("socket parent {} is not a real directory", parent.display()),
        ));
    }
    // SAFETY: `geteuid()` has no invariants.
    let uid = unsafe { libc::geteuid() };
    if meta.uid() != uid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("socket parent {} is not owned by current user", parent.display()),
        ));
    }
    // Enforce 0700 for our dedicated `/tmp/tempest-b-<uid>` fallback directory;
    // for any other config directory, reject group/world-writable permissions.
    if parent
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.starts_with("tempest-b-"))
    {
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    } else if meta.mode() & 0o022 != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "socket parent {} is group- or world-writable (mode {:o})",
                parent.display(),
                meta.mode() & 0o777
            ),
        ));
    }
    Ok(())
}

#[cfg(unix)]
struct InFlightGuard(Arc<AtomicUsize>);

#[cfg(unix)]
impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(unix)]
fn accept_loop(
    listener: std::os::unix::net::UnixListener,
    tx: UnboundedSender<IncomingBrowserRpc>,
    shutdown: Arc<AtomicBool>,
    in_flight: Arc<AtomicUsize>,
) {
    while !shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                if in_flight.fetch_add(1, Ordering::AcqRel) >= MAX_CONCURRENT_REQUESTS {
                    in_flight.fetch_sub(1, Ordering::AcqRel);
                    let mut stream = stream;
                    let _ = write_response(
                        &mut stream,
                        &RpcResponse::err(
                            serde_json::Value::Null,
                            BrowserError::new(
                                429,
                                "too_many_requests",
                                "Too many concurrent browser requests.",
                            ),
                        ),
                    );
                    continue;
                }
                let tx_conn = tx.clone();
                let shutdown_conn = shutdown.clone();
                let guard = InFlightGuard(in_flight.clone());
                let _ = std::thread::Builder::new().name("tempest-browser-conn".into()).spawn(
                    move || {
                        let _guard = guard;
                        handle_connection(stream, tx_conn, shutdown_conn);
                    },
                );
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

#[cfg(unix)]
enum ReadLineOutcome {
    Line(String),
    Eof,
    TooLarge,
    TimedOut,
    IoError,
}

/// Read a single newline-delimited UTF-8 line enforcing a strict **absolute**
/// deadline across all partial reads so slow-drip clients cannot hold slots open.
#[cfg(unix)]
fn read_line_with_deadline(
    stream: &mut std::os::unix::net::UnixStream,
    max_bytes: usize,
    timeout: Duration,
) -> ReadLineOutcome {
    let deadline = Instant::now() + timeout;
    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 4096];

    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return ReadLineOutcome::TimedOut;
        };
        if remaining.is_zero() {
            return ReadLineOutcome::TimedOut;
        }
        let _ = stream.set_read_timeout(Some(remaining));
        match stream.read(&mut chunk) {
            Ok(0) => {
                if buf.is_empty() {
                    return ReadLineOutcome::Eof;
                }
                break;
            }
            Ok(n) => {
                if let Some(pos) = chunk[..n].iter().position(|&b| b == b'\n') {
                    if buf.len() + pos + 1 > max_bytes {
                        return ReadLineOutcome::TooLarge;
                    }
                    buf.extend_from_slice(&chunk[..=pos]);
                    break;
                }
                if buf.len() + n > max_bytes {
                    return ReadLineOutcome::TooLarge;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return ReadLineOutcome::TimedOut;
            }
            Err(_) => return ReadLineOutcome::IoError,
        }
    }

    match String::from_utf8(buf) {
        Ok(line) => ReadLineOutcome::Line(line),
        Err(_) => ReadLineOutcome::IoError,
    }
}

/// Verify the Unix socket peer belongs to the same effective UID as this process.
#[cfg(unix)]
fn peer_matches_current_uid(stream: &std::os::unix::net::UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    #[cfg(target_os = "macos")]
    {
        let mut euid: libc::uid_t = 0;
        let mut egid: libc::gid_t = 0;
        // SAFETY: `getpeereid` writes into valid stack variables for a live Unix socket fd.
        let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) };
        if rc != 0 {
            return false;
        }
        // SAFETY: `geteuid()` has no invariants.
        let my_uid = unsafe { libc::geteuid() };
        euid == my_uid
    }
    #[cfg(target_os = "linux")]
    {
        let mut cred = libc::ucred { pid: 0, uid: u32::MAX, gid: u32::MAX };
        let mut len: libc::socklen_t = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `getsockopt(SO_PEERCRED)` writes a `ucred` for a connected Unix socket.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        if rc != 0 {
            return false;
        }
        // SAFETY: `geteuid()` has no invariants.
        let my_uid = unsafe { libc::geteuid() };
        cred.uid == my_uid
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = stream.as_raw_fd();
        true
    }
}

/// Query kernel-verified peer PID (`LOCAL_PEERPID` on macOS, `SO_PEERCRED` on Linux)
/// and walk its process ancestry off the main thread so `AppView` can bind callers
/// to their owning Tempest terminal.
#[cfg(unix)]
fn peer_ancestry_of(stream: &std::os::unix::net::UnixStream) -> Vec<u32> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        const SOL_LOCAL: libc::c_int = 0;
        const LOCAL_PEERPID: libc::c_int = 0x002;
        let mut pid: libc::pid_t = 0;
        let mut len: libc::socklen_t = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        // SAFETY: `getsockopt(LOCAL_PEERPID)` writes a `pid_t` for a connected Unix socket.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                SOL_LOCAL,
                LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast(),
                &mut len,
            )
        };
        if rc != 0 || pid <= 0 {
            return Vec::new();
        }
        let mut ancestry = Vec::with_capacity(8);
        let mut cur = pid;
        for _ in 0..32 {
            if cur <= 0 || ancestry.contains(&(cur as u32)) {
                break;
            }
            ancestry.push(cur as u32);
            match parent_pid_macos(cur) {
                Some(ppid) if ppid > 1 && ppid != cur => cur = ppid,
                _ => break,
            }
        }
        ancestry
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let mut cred = libc::ucred { pid: 0, uid: u32::MAX, gid: u32::MAX };
        let mut len: libc::socklen_t = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `getsockopt(SO_PEERCRED)` writes a `ucred` for a connected Unix socket.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        if rc != 0 || cred.pid <= 0 {
            return Vec::new();
        }
        let mut ancestry = Vec::with_capacity(8);
        let mut cur = cred.pid;
        for _ in 0..32 {
            if cur <= 0 || ancestry.contains(&(cur as u32)) {
                break;
            }
            ancestry.push(cur as u32);
            match parent_pid_linux(cur) {
                Some(ppid) if ppid > 1 && ppid != cur => cur = ppid,
                _ => break,
            }
        }
        ancestry
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = stream;
        Vec::new()
    }
}

#[cfg(target_os = "linux")]
fn parent_pid_linux(pid: libc::pid_t) -> Option<libc::pid_t> {
    // `/proc/<pid>/stat` format: `<pid> (<comm>) <state> <ppid> ...`.
    // Because `<comm>` may contain spaces or parentheses, slice after the last `)`.
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = stat.rsplit_once(')')?.1;
    let ppid = after_comm.split_whitespace().nth(1)?.parse::<libc::pid_t>().ok()?;
    (ppid > 0).then_some(ppid)
}

#[cfg(target_os = "macos")]
fn parent_pid_macos(pid: libc::pid_t) -> Option<libc::pid_t> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `proc_pidinfo(PROC_PIDTBSDINFO)` fills `proc_bsdinfo` of exact size.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    if n == size { Some(info.pbi_ppid as libc::pid_t) } else { None }
}

#[cfg(unix)]
fn handle_connection(
    mut stream: std::os::unix::net::UnixStream,
    tx: UnboundedSender<IncomingBrowserRpc>,
    shutdown: Arc<AtomicBool>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    if !peer_matches_current_uid(&stream) {
        let _ = write_response(
            &mut stream,
            &RpcResponse::err(
                serde_json::Value::Null,
                BrowserError::forbidden("unauthorized", "Browser socket peer UID mismatch."),
            ),
        );
        return;
    }

    let peer_ancestry = peer_ancestry_of(&stream);

    let line = match read_line_with_deadline(&mut stream, MAX_RPC_LINE_BYTES, REQUEST_READ_DEADLINE)
    {
        ReadLineOutcome::Line(line) => line,
        ReadLineOutcome::Eof | ReadLineOutcome::IoError => return,
        ReadLineOutcome::TooLarge => {
            let _ = write_response(
                &mut stream,
                &RpcResponse::err(
                    serde_json::Value::Null,
                    BrowserError::bad_request("Browser RPC request exceeded size limit."),
                ),
            );
            return;
        }
        ReadLineOutcome::TimedOut => {
            let _ = write_response(
                &mut stream,
                &RpcResponse::err(
                    serde_json::Value::Null,
                    BrowserError::timeout("Timed out reading browser RPC request."),
                ),
            );
            return;
        }
    };

    let envelope: RpcRequest = match serde_json::from_str(line.trim()) {
        Ok(env) => env,
        Err(err) => {
            let _ = write_response(
                &mut stream,
                &RpcResponse::err(
                    serde_json::Value::Null,
                    BrowserError::bad_request(format!("Malformed JSON-RPC request: {err}")),
                ),
            );
            return;
        }
    };

    let request = match BrowserRequest::from_method_and_params(&envelope.method, envelope.params) {
        Ok(req) => req,
        Err(err) => {
            let _ = write_response(&mut stream, &RpcResponse::err(envelope.id, err));
            return;
        }
    };

    let caller_canon_path = envelope
        .caller
        .worktree_path
        .as_deref()
        .or(envelope.caller.cwd.as_deref())
        .filter(|p| !tempest_core::hosts::is_host_path(p))
        .and_then(|p| std::fs::canonicalize(p).ok());

    let (reply_tx, mut reply_rx) = oneshot::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    let incoming = IncomingBrowserRpc {
        caller: envelope.caller,
        caller_canon_path,
        peer_ancestry,
        remote_identity: None,
        request,
        reply: reply_tx,
        cancelled: cancelled.clone(),
    };

    if tx.unbounded_send(incoming).is_err() {
        let _ = write_response(
            &mut stream,
            &RpcResponse::err(
                envelope.id,
                BrowserError::new(503, "app_shutting_down", "Tempest is shutting down."),
            ),
        );
        return;
    }

    // Wait for `AppView` while periodically checking whether the peer closed
    // the socket (so aborted `browser_wait` / `browser_request_user` clean up).
    let answer = loop {
        match reply_rx.try_recv() {
            Ok(Some(res)) => break res,
            Ok(None) => {
                if shutdown.load(Ordering::Relaxed) {
                    cancelled.store(true, Ordering::Release);
                    return;
                }
                if peer_disconnected(&stream) {
                    cancelled.store(true, Ordering::Release);
                    return;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                break Err(BrowserError::new(
                    503,
                    "app_shutting_down",
                    "Browser request was dropped before completing.",
                ));
            }
        }
    };

    let response = match answer {
        Ok(val) => RpcResponse::ok(envelope.id, val),
        Err(err) => RpcResponse::err(envelope.id, err),
    };
    let _ = write_response(&mut stream, &response);
}

#[cfg(unix)]
fn peer_disconnected(stream: &std::os::unix::net::UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    let mut byte = [0u8; 1];
    // SAFETY: non-blocking peek on a valid open Unix socket fd.
    let rc = unsafe {
        libc::recv(
            stream.as_raw_fd(),
            byte.as_mut_ptr().cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    if rc == 0 {
        return true;
    }
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        return !matches!(
            err.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
        );
    }
    false
}

#[cfg(unix)]
fn write_response(
    stream: &mut std::os::unix::net::UnixStream,
    response: &RpcResponse,
) -> std::io::Result<()> {
    let mut out = serde_json::to_string(response)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    out.push('\n');
    stream.write_all(out.as_bytes())?;
    stream.flush()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use tempest_core::config::Paths;

    #[test]
    fn binds_0600_socket_serves_request_reports_peer_pid_and_unlinks_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let sock = paths.browser_socket();

        let (server, mut rx) = BrowserServer::start(sock.clone()).unwrap();
        let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let my_pid = std::process::id();
        let responder = std::thread::spawn(move || {
            let incoming = futures::executor::block_on(async {
                use futures::StreamExt as _;
                rx.next().await.unwrap()
            });
            assert!(matches!(incoming.request, BrowserRequest::Tabs {}));
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            {
                assert_eq!(incoming.peer_ancestry.first().copied(), Some(my_pid));
            }
            let _ = incoming.reply.send(Ok(serde_json::json!({ "ok": true })));
        });

        let mut stream = UnixStream::connect(&sock).unwrap();
        let req = RpcRequest::new(1, BrowserCaller::default(), &BrowserRequest::Tabs {});
        let mut wire = serde_json::to_string(&req).unwrap();
        wire.push('\n');
        stream.write_all(wire.as_bytes()).unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        let resp: RpcResponse = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(resp.result, Some(serde_json::json!({ "ok": true })));

        responder.join().unwrap();
        drop(server);
        assert!(!sock.exists(), "socket must be unlinked on drop");
    }

    #[test]
    fn refuses_to_unlink_ordinary_file_at_socket_path() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("browser.sock");
        std::fs::write(&sock, b"do not delete me").unwrap();

        let err = match BrowserServer::start(sock.clone()) {
            Ok(_) => panic!("expected InvalidInput error"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(std::fs::read(&sock).unwrap(), b"do not delete me");
    }

    #[test]
    fn drop_does_not_unlink_a_replacement_socket_with_different_inode() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("browser.sock");
        let (server1, _rx1) = BrowserServer::start(sock.clone()).unwrap();
        // Simulate external replacement with a brand-new listener at the same path.
        std::fs::remove_file(&sock).unwrap();
        let (server2, _rx2) = BrowserServer::start(sock.clone()).unwrap();

        drop(server1);
        assert!(sock.exists(), "dropping old server must not unlink replacement socket");
        drop(server2);
        assert!(!sock.exists(), "dropping active server unlinks its own socket");
    }

    #[test]
    fn read_line_with_deadline_cuts_off_slow_drip_client() {
        let (mut server_end, mut client_end) = UnixStream::pair().unwrap();
        let writer = std::thread::spawn(move || {
            for _ in 0..8 {
                if client_end.write_all(b"a").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
        });
        let outcome = read_line_with_deadline(&mut server_end, 1024, Duration::from_millis(120));
        assert!(matches!(outcome, ReadLineOutcome::TimedOut));
        drop(server_end);
        let _ = writer.join();
    }
}
