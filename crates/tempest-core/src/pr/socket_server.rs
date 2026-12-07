//! HTTP-over-Unix-socket server (`pr-channel.sock`, `0600`) with Server-Sent
//! Events streaming and draft POST reception for the `tempest-pr` channel server.
//!
//! Ported from tempest2's `src/bun/pr/pr-socket-server.ts`. Runs strictly on
//! background threads so the main thread never blocks on socket I/O.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::monitor::DraftPostBody;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 1024 * 1024;
const MAX_ACTIVE_HANDSHAKES: usize = 32;
const REQUEST_READ_DEADLINE: Duration = Duration::from_secs(10);
const SSE_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(50);

// --- Pure helpers (`pr-socket-server.ts`) ---

/// Format a Server-Sent Event frame. Single-line payloads match tempest2's
/// exact `event: <event>\ndata: <data>\n\n`; multi-line payloads prefix each
/// line with `data: ` per the SSE specification.
pub fn format_sse(event: &str, data: &str) -> String {
    let mut out = format!("event: {event}\n");
    if data.is_empty() {
        out.push_str("data: \n");
    } else {
        for line in data.split('\n') {
            out.push_str("data: ");
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push('\n');
    out
}

/// Percent-encode one URL path segment (matching JavaScript `encodeURIComponent`).
pub fn percent_encode_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')')
        {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(hex_upper(byte >> 4));
            out.push(hex_upper(byte & 0x0f));
        }
    }
    out
}

fn hex_upper(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        10..=15 => (b'A' + (nibble - 10)) as char,
        _ => '0',
    }
}

/// Percent-decode a UTF-8 URL path segment. Returns `None` on malformed `%`
/// escapes or invalid UTF-8 sequences.
pub fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = from_hex(bytes[i + 1])?;
            let lo = from_hex(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn from_hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Extract and URL-decode the workspace identifier from `/workspace/<encoded>/...`.
/// Splits before decoding so `%2F` inside a full path stays within one segment.
pub fn extract_workspace(path: &str) -> Option<String> {
    let path = path.split('?').next().unwrap_or(path);
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() >= 2 && parts[0] == "workspace" {
        let decoded = percent_decode(parts[1])?;
        (!decoded.is_empty()).then_some(decoded)
    } else {
        None
    }
}

fn route_action(path: &str) -> Option<&str> {
    let path = path.split('?').next().unwrap_or(path);
    let mut parts = path.split('/').filter(|p| !p.is_empty());
    let _workspace_literal = parts.next()?;
    let _workspace_key = parts.next()?;
    parts.next()
}

// --- HTTP helpers ---

struct HttpRequest {
    method: String,
    path: String,
    body: Option<Vec<u8>>,
}

fn serialize_response(
    status_code: u16,
    status_text: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status_code} {status_text}\r\n");
    for (k, v) in headers {
        out.push_str(k);
        out.push_str(": ");
        out.push_str(v);
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    out.push_str(body);
    out.into_bytes()
}

fn ok_response(body: &str) -> Vec<u8> {
    let len = body.len().to_string();
    serialize_response(200, "OK", &[("Content-Type", "text/plain"), ("Content-Length", &len)], body)
}

fn not_found_response() -> Vec<u8> {
    let body = "Not Found";
    let len = body.len().to_string();
    serialize_response(
        404,
        "Not Found",
        &[("Content-Type", "text/plain"), ("Content-Length", &len)],
        body,
    )
}

fn sse_headers_response() -> Vec<u8> {
    serialize_response(
        200,
        "OK",
        &[
            ("Content-Type", "text/event-stream"),
            ("Cache-Control", "no-cache"),
            ("Connection", "keep-alive"),
        ],
        "",
    )
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn read_http_request<R: Read>(mut reader: R) -> Option<HttpRequest> {
    let deadline = Instant::now() + REQUEST_READ_DEADLINE;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];

    // 1. Read until `\r\n\r\n`.
    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES || Instant::now() >= deadline {
            return None;
        }
        match reader.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                if Instant::now() >= deadline {
                    return None;
                }
            }
            Err(_) => return None,
        }
    };

    let header_str = std::str::from_utf8(&buf[..header_end]).ok()?;
    let mut lines = header_str.split("\r\n");
    let request_line = lines.next()?;
    let mut req_parts = request_line.split_whitespace();
    let method = req_parts.next()?.to_owned();
    let path = req_parts.next()?.to_owned();

    let mut content_length: Option<usize> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = v.trim().parse::<usize>().ok();
        }
    }

    let body_start = header_end + 4;
    if method == "POST" {
        let expected = content_length.unwrap_or(0);
        if expected > MAX_BODY_BYTES {
            return None;
        }
        while buf.len() - body_start < expected {
            if Instant::now() >= deadline {
                return None;
            }
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.len() - body_start > MAX_BODY_BYTES {
                        return None;
                    }
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    if Instant::now() >= deadline {
                        return None;
                    }
                }
                Err(_) => return None,
            }
        }
        if buf.len() - body_start < expected {
            return None;
        }
        let body = if expected > 0 {
            Some(buf[body_start..body_start + expected].to_vec())
        } else {
            let rest = &buf[body_start..];
            (!rest.is_empty()).then(|| rest.to_vec())
        };
        Some(HttpRequest { method, path, body })
    } else {
        Some(HttpRequest { method, path, body: None })
    }
}

// --- PrSocketServer ---

type DraftCallback = Arc<dyn Fn(String, DraftPostBody) + Send + Sync>;

#[cfg(unix)]
type SseMap = Arc<Mutex<HashMap<String, Vec<std::os::unix::net::UnixStream>>>>;

/// Background Unix-domain socket server for `pr-channel.sock`.
pub struct PrSocketServer {
    socket_path: PathBuf,
    shutdown: Arc<AtomicBool>,
    #[cfg(unix)]
    sse_clients: SseMap,
    #[cfg(test)]
    worker: Option<std::thread::JoinHandle<()>>,
}

impl PrSocketServer {
    /// Bind `socket_path` (`0600`) and spawn the background accept thread.
    pub fn start(
        socket_path: PathBuf,
        on_draft: impl Fn(String, DraftPostBody) + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
            use std::os::unix::net::{UnixListener, UnixStream};

            if let Some(parent) = socket_path.parent() {
                ensure_parent_dir(parent)?;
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
                            format!("pr-channel.sock already active at {}", socket_path.display()),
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

            let shutdown = Arc::new(AtomicBool::new(false));
            let shutdown_bg = shutdown.clone();
            let sse_clients: SseMap = Arc::new(Mutex::new(HashMap::new()));
            let sse_bg = sse_clients.clone();
            let callback: DraftCallback = Arc::new(on_draft);
            let active_handshakes = Arc::new(AtomicUsize::new(0));
            let cleanup_path = socket_path.clone();

            let _handle = std::thread::Builder::new()
                .name("tempest-pr-channel-sock".into())
                .spawn(move || {
                    accept_loop(listener, sse_bg.clone(), callback, shutdown_bg, active_handshakes);
                    close_all_sse_clients(&sse_bg);
                    if let Ok(_lock) = acquire_socket_lock(&cleanup_path)
                        && let Ok(meta) = std::fs::symlink_metadata(&cleanup_path)
                        && meta.file_type().is_socket()
                        && (meta.dev(), meta.ino()) == bound_id
                    {
                        let _ = std::fs::remove_file(&cleanup_path);
                    }
                })?;

            Ok(Self {
                socket_path,
                shutdown,
                sse_clients,
                #[cfg(test)]
                worker: Some(_handle),
            })
        }

        #[cfg(not(unix))]
        {
            let _ = (socket_path, on_draft);
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "pr-channel.sock requires Unix domain sockets",
            ))
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Push a Server-Sent Event to all connected clients for `workspace`.
    /// Dead or unresponsive clients are removed automatically.
    pub fn send_event(&self, workspace: &str, event: &str, data: &str) {
        #[cfg(unix)]
        {
            let message = format_sse(event, data);
            let bytes = message.as_bytes();
            let mut clients_guard = self.sse_clients.lock().unwrap_or_else(|e| e.into_inner());
            let Some(clients) = clients_guard.get_mut(workspace) else {
                return;
            };
            clients.retain_mut(|stream| {
                let ok = stream.write_all(bytes).is_ok() && stream.flush().is_ok();
                if !ok {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                }
                ok
            });
            if clients.is_empty() {
                clients_guard.remove(workspace);
            }
        }
        #[cfg(not(unix))]
        let _ = (workspace, event, data);
    }

    /// True if at least one SSE client is currently registered for `workspace`.
    pub fn has_clients(&self, workspace: &str) -> bool {
        #[cfg(unix)]
        {
            let clients = self.sse_clients.lock().unwrap_or_else(|e| e.into_inner());
            clients.get(workspace).is_some_and(|v| !v.is_empty())
        }
        #[cfg(not(unix))]
        {
            let _ = workspace;
            false
        }
    }

    /// Signal the server to stop and disconnect all SSE clients without blocking.
    /// Socket file cleanup happens on the background accept thread.
    pub fn stop(&self) {
        self.shutdown.store(true, Ordering::Release);
        #[cfg(unix)]
        close_all_sse_clients(&self.sse_clients);
    }

    /// Stop the server and wait for the background thread and socket cleanup to finish.
    #[cfg(test)]
    pub fn stop_and_wait(mut self) {
        self.stop();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for PrSocketServer {
    fn drop(&mut self) {
        self.stop();
        #[cfg(test)]
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(unix)]
fn close_all_sse_clients(sse_clients: &SseMap) {
    let mut guard = sse_clients.lock().unwrap_or_else(|e| e.into_inner());
    for (_, clients) in guard.drain() {
        for stream in clients {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

#[cfg(unix)]
fn accept_loop(
    listener: std::os::unix::net::UnixListener,
    sse_clients: SseMap,
    callback: DraftCallback,
    shutdown: Arc<AtomicBool>,
    active_handshakes: Arc<AtomicUsize>,
) {
    while !shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                if active_handshakes.load(Ordering::Acquire) >= MAX_ACTIVE_HANDSHAKES {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    continue;
                }
                active_handshakes.fetch_add(1, Ordering::AcqRel);
                let sse_clients = sse_clients.clone();
                let callback = callback.clone();
                let active = active_handshakes.clone();
                let spawned = std::thread::Builder::new()
                    .name("tempest-pr-channel-conn".into())
                    .spawn(move || {
                        handle_connection(stream, &sse_clients, &callback);
                        active.fetch_sub(1, Ordering::AcqRel);
                    });
                if spawned.is_err() {
                    active_handshakes.fetch_sub(1, Ordering::AcqRel);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(ACCEPT_POLL_INTERVAL);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                std::thread::sleep(ACCEPT_POLL_INTERVAL);
            }
        }
    }
}

#[cfg(unix)]
fn peer_is_current_user(stream: &std::os::unix::net::UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    // SAFETY: `geteuid()` has no invariants.
    let my_uid = unsafe { libc::geteuid() };
    #[cfg(target_os = "macos")]
    {
        let mut euid: libc::uid_t = u32::MAX;
        let mut egid: libc::gid_t = u32::MAX;
        // SAFETY: valid fd and initialized out pointers.
        let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) };
        rc == 0 && euid == my_uid
    }
    #[cfg(target_os = "linux")]
    {
        let mut cred = libc::ucred { pid: 0, uid: u32::MAX, gid: u32::MAX };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: valid fd and correctly sized ucred buffer.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        rc == 0 && cred.uid == my_uid
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (stream, my_uid);
        true
    }
}

#[cfg(unix)]
fn handle_connection(
    mut stream: std::os::unix::net::UnixStream,
    sse_clients: &SseMap,
    callback: &DraftCallback,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(SSE_WRITE_TIMEOUT));

    if !peer_is_current_user(&stream) {
        let _ = stream.shutdown(std::net::Shutdown::Both);
        return;
    }

    let Some(req) = read_http_request(&mut stream) else {
        let _ = stream.write_all(&not_found_response());
        let _ = stream.shutdown(std::net::Shutdown::Both);
        return;
    };

    let Some(workspace) = extract_workspace(&req.path) else {
        let _ = stream.write_all(&not_found_response());
        let _ = stream.shutdown(std::net::Shutdown::Both);
        return;
    };

    match req.method.as_str() {
        "GET" if route_action(&req.path).is_none_or(|a| a == "events") => {
            if stream.write_all(&sse_headers_response()).is_err() || stream.flush().is_err() {
                let _ = stream.shutdown(std::net::Shutdown::Both);
                return;
            }
            let mut guard = sse_clients.lock().unwrap_or_else(|e| e.into_inner());
            guard.entry(workspace).or_default().push(stream);
        }
        "POST" if route_action(&req.path).is_none_or(|a| a == "draft") => {
            let Some(body) = req.body else {
                let _ = stream.write_all(&not_found_response());
                let _ = stream.shutdown(std::net::Shutdown::Both);
                return;
            };
            let Ok(draft) = serde_json::from_slice::<DraftPostBody>(&body) else {
                let _ = stream.write_all(&not_found_response());
                let _ = stream.shutdown(std::net::Shutdown::Both);
                return;
            };
            let _ = stream.write_all(&ok_response("accepted"));
            let _ = stream.flush();
            let _ = stream.shutdown(std::net::Shutdown::Both);
            callback(workspace, draft);
        }
        _ => {
            let _ = stream.write_all(&not_found_response());
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

#[cfg(unix)]
fn ensure_parent_dir(parent: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    if let Ok(meta) = std::fs::symlink_metadata(parent) {
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Socket parent {} is not a real directory", parent.display()),
            ));
        }
        // SAFETY: `geteuid()` has no invariants.
        let uid = unsafe { libc::geteuid() };
        if meta.uid() != uid {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("Socket parent {} is not owned by current user", parent.display()),
            ));
        }
        return Ok(());
    }
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
    // Tighten only if this is a `/tmp/tempest-p-*` fallback directory.
    if parent.starts_with("/tmp/tempest-p-") {
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

#[cfg(unix)]
struct SocketLock(std::fs::File);

#[cfg(unix)]
impl Drop for SocketLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: `self.0` is an open lock file descriptor.
        let _ = unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(unix)]
fn acquire_socket_lock(socket_path: &Path) -> std::io::Result<SocketLock> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    let mut lock_os = socket_path.as_os_str().to_os_string();
    lock_os.push(".lock");
    let lock_path = PathBuf::from(lock_os);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock_path)?;
    // SAFETY: `file` is an open file descriptor.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(SocketLock(file))
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;

    use super::*;

    // ============================================================
    // Helper tests (ported from pr-socket-server.test.ts)
    // ============================================================

    #[test]
    fn extract_workspace_matches_tempest2_cases() {
        assert_eq!(
            extract_workspace("/workspace/my-project/events").as_deref(),
            Some("my-project")
        );
        assert_eq!(extract_workspace("/workspace/test-ws/draft").as_deref(), Some("test-ws"));
        assert_eq!(extract_workspace("/workspace/default").as_deref(), Some("default"));
        assert_eq!(
            extract_workspace("/workspace/%2FUsers%2Falice%2Frepo%2Fws/events").as_deref(),
            Some("/Users/alice/repo/ws")
        );
        assert_eq!(extract_workspace("/workspace/%E0%A4%A/events"), None);
        assert_eq!(extract_workspace("/api/health"), None);
        assert_eq!(extract_workspace("/"), None);
        assert_eq!(extract_workspace(""), None);
        assert_eq!(extract_workspace("/workspace"), None);
        assert_eq!(extract_workspace("/workspace/"), None);
    }

    #[test]
    fn format_sse_matches_tempest2_cases() {
        let result = format_sse("new_comment", r#"{"body":"test"}"#);
        assert_eq!(result, "event: new_comment\ndata: {\"body\":\"test\"}\n\n");
        assert!(format_sse("ping", "{}").ends_with("\n\n"));

        let multi = format_sse("msg", "line 1\nline 2");
        assert_eq!(multi, "event: msg\ndata: line 1\ndata: line 2\n\n");
    }

    #[test]
    fn percent_encode_roundtrips_paths_with_spaces_and_unicode() {
        let path = "/Users/alice/my repo/feat cafés";
        let encoded = percent_encode_segment(path);
        assert!(!encoded.contains('/'));
        assert_eq!(percent_decode(&encoded).as_deref(), Some(path));
    }

    // ============================================================
    // Live Unix-socket integration tests
    // ============================================================

    #[test]
    fn socket_server_streams_sse_and_receives_drafts_over_unix_socket() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths::new(dir.path());
        let sock_path = paths.pr_channel_socket();

        let (tx, rx) = mpsc::channel();
        let server = PrSocketServer::start(sock_path.clone(), move |ws, draft| {
            let _ = tx.send((ws, draft));
        })
        .unwrap();

        let mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let workspace = "/Users/alice/repo/ws";
        let encoded = percent_encode_segment(workspace);

        // 1. Connect SSE client.
        let mut sse = UnixStream::connect(&sock_path).unwrap();
        sse.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        write!(
            sse,
            "GET /workspace/{encoded}/events HTTP/1.1\r\nAccept: text/event-stream\r\n\r\n"
        )
        .unwrap();
        sse.flush().unwrap();

        let mut reader = BufReader::new(sse);
        let mut header_block = String::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            header_block.push_str(&line);
            if line == "\r\n" {
                break;
            }
        }
        assert!(header_block.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(header_block.contains("Content-Type: text/event-stream"));

        // Wait briefly for the server thread to register the SSE stream.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !server.has_clients(workspace) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(server.has_clients(workspace));

        // 2. Push an event and read it on the SSE stream.
        server.send_event(workspace, "new_comment", r#"{"node_id":"N1","author":"bob"}"#);
        let mut ev_line = String::new();
        let mut data_line = String::new();
        let mut blank_line = String::new();
        reader.read_line(&mut ev_line).unwrap();
        reader.read_line(&mut data_line).unwrap();
        reader.read_line(&mut blank_line).unwrap();
        assert_eq!(ev_line, "event: new_comment\n");
        assert_eq!(data_line, "data: {\"node_id\":\"N1\",\"author\":\"bob\"}\n");
        assert_eq!(blank_line, "\n");

        // 3. POST a draft and verify 200 OK + callback receipt.
        let body = serde_json::json!({
            "node_id": "N1",
            "reply_text": "Done!",
            "has_code_change": true,
            "commit_description": "Fix check",
            "commit_ref": "abc123"
        })
        .to_string();
        let mut post = UnixStream::connect(&sock_path).unwrap();
        post.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        write!(
            post,
            "POST /workspace/{encoded}/draft HTTP/1.1\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
        post.flush().unwrap();
        let mut resp = String::new();
        post.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(resp.ends_with("\r\n\r\naccepted"));

        let (got_ws, got_draft) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(got_ws, workspace);
        assert_eq!(got_draft.node_id, "N1");
        assert_eq!(got_draft.reply_text, "Done!");
        assert!(got_draft.has_code_change);
        assert_eq!(got_draft.commit_ref.as_deref(), Some("abc123"));

        // 4. Invalid JSON POST returns 404.
        let mut bad = UnixStream::connect(&sock_path).unwrap();
        bad.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        write!(bad, "POST /workspace/{encoded}/draft HTTP/1.1\r\nContent-Length: 2\r\n\r\n{{}}")
            .unwrap();
        let mut bad_resp = String::new();
        bad.read_to_string(&mut bad_resp).unwrap();
        assert!(bad_resp.starts_with("HTTP/1.1 404 Not Found\r\n"));

        server.stop_and_wait();
        assert!(!sock_path.exists());
    }
}
