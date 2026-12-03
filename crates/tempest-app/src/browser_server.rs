//! Local-only Unix domain socket server (`browser.sock`, `0600`) bridging
//! `tempest mcp` / `tempest browser` requests to `AppView`.
//!
//! Approved narrow exception in `PLAN.md` Phase 4: carries browser automation
//! requests only, never terminal or general control. Runs strictly off the main
//! thread and forwards parsed requests over an async channel.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
use futures::channel::oneshot;
use tempest_core::browser::protocol::{
    BrowserCaller, BrowserError, BrowserRequest, MAX_RPC_LINE_BYTES, RpcRequest, RpcResponse,
};

const MAX_CONCURRENT_REQUESTS: usize = 32;

/// One validated browser RPC forwarded from `browser.sock` into `AppView`.
pub struct IncomingBrowserRpc {
    pub caller: BrowserCaller,
    pub request: BrowserRequest,
    pub reply: oneshot::Sender<Result<serde_json::Value, BrowserError>>,
    /// Set to `true` if the client disconnects before the reply is sent.
    pub cancelled: Arc<AtomicBool>,
}

/// Handle owning the background listener thread and the bound `browser.sock` path.
pub struct BrowserServer {
    shutdown: Arc<AtomicBool>,
    socket_path: PathBuf,
}

impl BrowserServer {
    /// Bind `socket_path` (`0600`) and spawn the background accept thread.
    /// Returns the server handle and the receiver `AppView` consumes.
    pub fn start(
        socket_path: PathBuf,
    ) -> std::io::Result<(Self, UnboundedReceiver<IncomingBrowserRpc>)> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            use std::os::unix::net::{UnixListener, UnixStream};

            if let Some(parent) = socket_path.parent() {
                ensure_private_parent(parent)?;
            }
            if socket_path.exists() {
                // Probe before unlinking so a second Tempest instance never clobbers a live socket.
                if UnixStream::connect(&socket_path).is_ok() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AddrInUse,
                        format!("browser.sock already active at {}", socket_path.display()),
                    ));
                }
                let _ = std::fs::remove_file(&socket_path);
            }

            let listener = UnixListener::bind(&socket_path)?;
            std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;
            listener.set_nonblocking(true)?;

            let (tx, rx) = mpsc::unbounded();
            let shutdown = Arc::new(AtomicBool::new(false));
            let shutdown_bg = shutdown.clone();
            let in_flight = Arc::new(AtomicUsize::new(0));

            std::thread::Builder::new()
                .name("tempest-browser-sock".into())
                .spawn(move || accept_loop(listener, tx, shutdown_bg, in_flight))?;

            Ok((Self { shutdown, socket_path }, rx))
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
        self.shutdown.store(true, Ordering::Relaxed);
        let _ = std::fs::remove_file(&self.socket_path);
    }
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
    // Enforce 0700 only for our dedicated `/tmp/tempest-b-<uid>` fallback directory
    // so we never alter the permissions of an arbitrary user config directory.
    if parent
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.starts_with("tempest-b-"))
    {
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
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
fn handle_connection(
    mut stream: std::os::unix::net::UnixStream,
    tx: UnboundedSender<IncomingBrowserRpc>,
    shutdown: Arc<AtomicBool>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let Ok(read_clone) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_clone).take((MAX_RPC_LINE_BYTES + 1) as u64);
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) => return,
        Ok(_) if line.len() > MAX_RPC_LINE_BYTES => {
            let _ = write_response(
                &mut stream,
                &RpcResponse::err(
                    serde_json::Value::Null,
                    BrowserError::bad_request("Browser RPC request exceeded size limit."),
                ),
            );
            return;
        }
        Ok(_) => {}
        Err(_) => return,
    }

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

    let (reply_tx, mut reply_rx) = oneshot::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    let incoming = IncomingBrowserRpc {
        caller: envelope.caller,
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
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use tempest_core::config::Paths;

    #[test]
    fn binds_0600_socket_serves_request_and_unlinks_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let sock = paths.browser_socket();

        let (server, mut rx) = BrowserServer::start(sock.clone()).unwrap();
        let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let responder = std::thread::spawn(move || {
            let incoming = futures::executor::block_on(async {
                use futures::StreamExt as _;
                rx.next().await.unwrap()
            });
            assert!(matches!(incoming.request, BrowserRequest::Tabs {}));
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
}
