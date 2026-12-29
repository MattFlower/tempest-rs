//! HTTP-over-Unix-socket server (`pr-channel.sock`, `0600`) with Server-Sent
//! Events streaming and draft POST reception for the `tempest-pr` channel server.
//!
//! Ported from tempest2's `src/bun/pr/pr-socket-server.ts`. Runs strictly on
//! background threads so the main thread never blocks on socket I/O or locks
//! held across writes.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::monitor::DraftPostBody;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 1024 * 1024;
const MAX_ACTIVE_HANDSHAKES: usize = 32;
const MAX_SSE_CLIENTS_PER_WORKSPACE: usize = 16;
const MAX_TOTAL_SSE_CLIENTS: usize = 128;
const MAX_PENDING_EVENTS_PER_WORKSPACE: usize = 256;
/// What waited for a client when it connected, and as many again that come
/// while it is sent those.
const MAX_QUEUED_EVENTS_PER_CLIENT: usize = 2 * MAX_PENDING_EVENTS_PER_WORKSPACE;
const REQUEST_READ_DEADLINE: Duration = Duration::from_secs(10);
const SSE_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(50);
const REAP_INTERVAL: Duration = Duration::from_secs(2);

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

fn service_unavailable_response() -> Vec<u8> {
    let body = "Too Many Subscribers";
    let len = body.len().to_string();
    serialize_response(
        503,
        "Service Unavailable",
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

/// Draft handler callback: returns `true` if the draft was accepted by an active
/// monitor, or `false` if the workspace is not actively monitored.
type DraftCallback = Arc<dyn Fn(String, DraftPostBody) -> bool + Send + Sync>;

/// An event for a workspace's clients, shared by those it is queued for.
#[cfg(unix)]
struct SseEvent {
    /// Its place in the order the events were sent in.
    seq: u64,
    frame: String,
    /// Whether a client has got it. Read and written under the registry's lock.
    delivered: AtomicBool,
}

#[cfg(unix)]
type SseQueue = VecDeque<Arc<SseEvent>>;

/// Add `events` to `queue` in the order they were sent in, and keep the newest
/// `limit`.
#[cfg(unix)]
fn enqueue(queue: &mut SseQueue, events: impl IntoIterator<Item = Arc<SseEvent>>, limit: usize) {
    queue.extend(events);
    queue.make_contiguous().sort_by_key(|event| event.seq);
    queue.drain(..queue.len().saturating_sub(limit));
}

/// A subscriber, registered from before it is sent anything until it is gone.
#[cfg(unix)]
struct SseClient {
    id: u64,
    stream: Arc<std::os::unix::net::UnixStream>,
    /// Whether a thread is writing to `stream`. No other thread may, and that
    /// one goes on until it finds `queue` empty.
    has_writer: bool,
    /// The event being written.
    sending: Option<Arc<SseEvent>>,
    /// The events to write after it.
    queue: SseQueue,
}

#[cfg(unix)]
impl SseClient {
    fn is_idle(&self) -> bool {
        !self.has_writer && self.queue.is_empty()
    }

    fn is_yet_to_get(&self, event: &SseEvent) -> bool {
        self.sending.iter().chain(&self.queue).any(|own| own.seq == event.seq)
    }
}

#[cfg(unix)]
#[derive(Default)]
struct SseRegistry {
    clients: HashMap<String, Vec<SseClient>>,
    /// Events for workspaces that have no client, for the next one to connect.
    /// A workspace that has clients has none here: what one of them was not
    /// sent goes to another.
    pending: HashMap<String, SseQueue>,
    last_seq: u64,
}

#[cfg(unix)]
impl SseRegistry {
    fn total_clients(&self) -> usize {
        self.clients.values().map(Vec::len).sum()
    }

    /// Forget clients whose other end has closed. One that has events left is
    /// for the thread that writes them to remove, which passes them on.
    fn reap_closed(&mut self) {
        self.clients.retain(|_, list| {
            list.retain(|client| {
                let keep = !client.is_idle() || is_stream_alive(&client.stream);
                if !keep {
                    let _ = client.stream.shutdown(std::net::Shutdown::Both);
                }
                keep
            });
            !list.is_empty()
        });
    }

    /// Register a client along with the events that waited for one, unless
    /// there are too many. The caller is its writer, see [`write_queued`].
    fn add_client(
        &mut self,
        workspace: &str,
        id: u64,
        stream: &Arc<std::os::unix::net::UnixStream>,
    ) -> bool {
        self.reap_closed();
        if self.clients.get(workspace).map_or(0, Vec::len) >= MAX_SSE_CLIENTS_PER_WORKSPACE
            || self.total_clients() >= MAX_TOTAL_SSE_CLIENTS
        {
            return false;
        }
        let queue = self.pending.remove(workspace).unwrap_or_default();
        self.clients.entry(workspace.to_owned()).or_default().push(SseClient {
            id,
            stream: stream.clone(),
            has_writer: true,
            sending: None,
            queue,
        });
        true
    }

    /// Queue an event for every client of `workspace`, or for the next one to
    /// connect. [`deliver_queued`] then sends it.
    fn queue_event(&mut self, workspace: &str, frame: String) {
        self.reap_closed();
        self.last_seq += 1;
        let event =
            Arc::new(SseEvent { seq: self.last_seq, frame, delivered: AtomicBool::new(false) });
        match self.clients.get_mut(workspace) {
            Some(list) => {
                for client in list {
                    enqueue(&mut client.queue, [event.clone()], MAX_QUEUED_EVENTS_PER_CLIENT);
                }
            }
            None => self.add_pending(workspace, [event]),
        }
    }

    fn add_pending(&mut self, workspace: &str, events: impl IntoIterator<Item = Arc<SseEvent>>) {
        let queue = self.pending.entry(workspace.to_owned()).or_default();
        enqueue(queue, events, MAX_PENDING_EVENTS_PER_WORKSPACE);
    }

    /// A client that has events queued and no thread writing them. The caller
    /// becomes its writer, see [`write_queued`].
    fn claim_client(
        &mut self,
        workspace: &str,
    ) -> Option<(u64, Arc<std::os::unix::net::UnixStream>)> {
        let list = self.clients.get_mut(workspace)?;
        let client = list.iter_mut().find(|c| !c.has_writer && !c.queue.is_empty())?;
        client.has_writer = true;
        Some((client.id, client.stream.clone()))
    }

    /// For a client's writer, once it has written the event it had: the next
    /// one. With none left the client has no writer any more. Also `None` when
    /// the client was removed meanwhile.
    fn next_event(&mut self, workspace: &str, id: u64) -> Option<Arc<SseEvent>> {
        let client = self.clients.get_mut(workspace)?.iter_mut().find(|c| c.id == id)?;
        if let Some(sent) = client.sending.take() {
            sent.delivered.store(true, Ordering::Relaxed);
        }
        client.sending = client.queue.pop_front();
        client.has_writer = client.sending.is_some();
        client.sending.clone()
    }

    /// Remove a client that could not be written to. Events that nobody else
    /// got or is about to get go to another client of the workspace, which
    /// [`deliver_queued`] then sends them, or wait for the next to connect.
    fn remove_client(&mut self, workspace: &str, id: u64) {
        let Some(list) = self.clients.get_mut(workspace) else { return };
        let Some(index) = list.iter().position(|c| c.id == id) else { return };
        let gone = list.remove(index);
        let _ = gone.stream.shutdown(std::net::Shutdown::Both);
        let mut unsent: Vec<_> = gone.sending.into_iter().chain(gone.queue).collect();
        unsent.retain(|event| {
            !event.delivered.load(Ordering::Relaxed) && !list.iter().any(|c| c.is_yet_to_get(event))
        });
        if let Some(other) = list.first_mut() {
            enqueue(&mut other.queue, unsent, MAX_QUEUED_EVENTS_PER_CLIENT);
            return;
        }
        self.clients.remove(workspace);
        if !unsent.is_empty() {
            self.add_pending(workspace, unsent);
        }
    }
}

#[cfg(unix)]
type SseState = Arc<Mutex<SseRegistry>>;

/// Background Unix-domain socket server for `pr-channel.sock`.
pub struct PrSocketServer {
    socket_path: PathBuf,
    shutdown: Arc<AtomicBool>,
    stopped: Arc<(Mutex<bool>, Condvar)>,
    #[cfg(unix)]
    sse: SseState,
    #[cfg(test)]
    worker: Option<std::thread::JoinHandle<()>>,
}

impl PrSocketServer {
    /// Bind `socket_path` (`0600`) and spawn the background accept thread.
    /// `on_draft` must return `true` if an active monitor accepted the draft
    /// (server responds `200 OK`) or `false` to reject with `404 Not Found`.
    pub fn start(
        socket_path: PathBuf,
        on_draft: impl Fn(String, DraftPostBody) -> bool + Send + Sync + 'static,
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
            let stopped = Arc::new((Mutex::new(false), Condvar::new()));
            let stopped_bg = stopped.clone();
            let sse: SseState = Arc::new(Mutex::new(SseRegistry::default()));
            let sse_bg = sse.clone();
            let callback: DraftCallback = Arc::new(on_draft);
            let active_handshakes = Arc::new(AtomicUsize::new(0));
            let next_client_id = Arc::new(AtomicU64::new(1));
            let cleanup_path = socket_path.clone();

            let _handle = std::thread::Builder::new()
                .name("tempest-pr-channel-sock".into())
                .spawn(move || {
                    accept_loop(
                        listener,
                        sse_bg.clone(),
                        callback,
                        shutdown_bg,
                        active_handshakes,
                        next_client_id,
                    );
                    close_all_sse_clients(&sse_bg);
                    if let Ok(_lock) = acquire_socket_lock(&cleanup_path)
                        && let Ok(meta) = std::fs::symlink_metadata(&cleanup_path)
                        && meta.file_type().is_socket()
                        && (meta.dev(), meta.ino()) == bound_id
                    {
                        let _ = std::fs::remove_file(&cleanup_path);
                    }
                    let (lock, cvar) = &*stopped_bg;
                    let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
                    *done = true;
                    cvar.notify_all();
                })?;

            Ok(Self {
                socket_path,
                shutdown,
                stopped,
                sse,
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
    /// Never holds the SSE registry mutex across socket writes. A client that
    /// another thread is writing to, such as one still being sent what waited
    /// for it, gets the event from that thread. If no client receives it, it is
    /// buffered for the next one that subscribes for `workspace`.
    pub fn send_event(&self, workspace: &str, event: &str, data: &str) {
        self.send_event_if(workspace, event, data, || true);
    }

    /// [`Self::send_event`], unless `wanted` answers no. It is asked under the
    /// lock that [`Self::clear_workspace`] takes: once it answers no and the
    /// workspace is then cleared, no such event is left for a later client. It
    /// must not block.
    pub fn send_event_if(
        &self,
        workspace: &str,
        event: &str,
        data: &str,
        wanted: impl FnOnce() -> bool,
    ) {
        #[cfg(unix)]
        {
            let frame = format_sse(event, data);
            {
                let mut guard = self.sse.lock().unwrap_or_else(|e| e.into_inner());
                if !wanted() {
                    return;
                }
                guard.queue_event(workspace, frame);
            }
            deliver_queued(&self.sse, workspace);
        }
        #[cfg(not(unix))]
        let _ = (workspace, event, data, wanted);
    }

    /// Drop any buffered events and disconnect SSE clients for `workspace`
    /// (call off the main thread when one worktree stops monitoring).
    pub fn clear_workspace(&self, workspace: &str) {
        #[cfg(unix)]
        {
            let removed = {
                let mut guard = self.sse.lock().unwrap_or_else(|e| e.into_inner());
                guard.pending.remove(workspace);
                guard.clients.remove(workspace).unwrap_or_default()
            };
            for client in removed {
                let _ = client.stream.shutdown(std::net::Shutdown::Both);
            }
        }
        #[cfg(not(unix))]
        let _ = workspace;
    }

    /// True if at least one SSE client is connected for `workspace`, also when it
    /// is still being sent what waited for it.
    pub fn has_clients(&self, workspace: &str) -> bool {
        #[cfg(unix)]
        {
            let mut guard = self.sse.lock().unwrap_or_else(|e| e.into_inner());
            guard.reap_closed();
            guard.clients.get(workspace).is_some_and(|v| !v.is_empty())
        }
        #[cfg(not(unix))]
        {
            let _ = workspace;
            false
        }
    }

    /// Signal the server to stop WITHOUT acquiring any lock or performing I/O.
    /// Safe to call directly on the GUI thread; the background accept thread
    /// disconnects all SSE clients and unlinks the socket.
    pub fn stop(&self) {
        self.shutdown.store(true, Ordering::Release);
    }

    /// Block a background thread until the server has closed its listener and
    /// unlinked `socket_path` (never call on the GUI thread).
    pub fn wait_stopped(&self) {
        self.stop();
        let (lock, cvar) = &*self.stopped;
        let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*done {
            done = cvar.wait(done).unwrap_or_else(|e| e.into_inner());
        }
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
fn close_all_sse_clients(sse: &SseState) {
    let drained: Vec<SseClient> = {
        let mut guard = sse.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending.clear();
        guard.clients.drain().flat_map(|(_, v)| v).collect()
    };
    for client in drained {
        let _ = client.stream.shutdown(std::net::Shutdown::Both);
    }
}

/// Write a client what is queued for it, until nothing is left or it is gone.
/// For the thread that is its writer: see [`SseClient::has_writer`]. Follow with
/// [`deliver_queued`], for events that a client that is gone leaves to another.
#[cfg(unix)]
fn write_queued(
    sse: &SseState,
    workspace: &str,
    id: u64,
    mut stream: &std::os::unix::net::UnixStream,
) {
    loop {
        // The lock is let go of at the end of this statement, before the write.
        let next = sse.lock().unwrap_or_else(|e| e.into_inner()).next_event(workspace, id);
        let Some(event) = next else { return };
        if stream.write_all(event.frame.as_bytes()).is_err() || stream.flush().is_err() {
            sse.lock().unwrap_or_else(|e| e.into_inner()).remove_client(workspace, id);
            return;
        }
    }
}

/// Write the clients of `workspace` what is queued for them, but for those that
/// another thread is writing to: that one goes on until nothing is queued.
#[cfg(unix)]
fn deliver_queued(sse: &SseState, workspace: &str) {
    loop {
        let claimed = sse.lock().unwrap_or_else(|e| e.into_inner()).claim_client(workspace);
        let Some((id, stream)) = claimed else { return };
        write_queued(sse, workspace, id, &stream);
    }
}

#[cfg(unix)]
fn is_stream_alive(stream: &std::os::unix::net::UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    let mut byte: u8 = 0;
    // SAFETY: valid fd and 1-byte stack buffer; non-blocking peek.
    let rc = unsafe {
        libc::recv(
            stream.as_raw_fd(),
            (&mut byte as *mut u8).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    if rc > 0 {
        return true;
    }
    if rc == 0 {
        return false;
    }
    let err = std::io::Error::last_os_error();
    matches!(err.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted)
}

#[cfg(unix)]
fn accept_loop(
    listener: std::os::unix::net::UnixListener,
    sse: SseState,
    callback: DraftCallback,
    shutdown: Arc<AtomicBool>,
    active_handshakes: Arc<AtomicUsize>,
    next_client_id: Arc<AtomicU64>,
) {
    let mut last_reap = Instant::now();
    while !shutdown.load(Ordering::Acquire) {
        if last_reap.elapsed() >= REAP_INTERVAL {
            sse.lock().unwrap_or_else(|e| e.into_inner()).reap_closed();
            last_reap = Instant::now();
        }
        match listener.accept() {
            Ok((stream, _)) => {
                if active_handshakes.load(Ordering::Acquire) >= MAX_ACTIVE_HANDSHAKES {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    continue;
                }
                active_handshakes.fetch_add(1, Ordering::AcqRel);
                let sse = sse.clone();
                let callback = callback.clone();
                let active = active_handshakes.clone();
                let client_id = next_client_id.fetch_add(1, Ordering::Relaxed);
                let spawned = std::thread::Builder::new()
                    .name("tempest-pr-channel-conn".into())
                    .spawn(move || {
                        handle_connection(stream, client_id, &sse, &callback);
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
pub(crate) fn peer_is_current_user(stream: &std::os::unix::net::UnixStream) -> bool {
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
    client_id: u64,
    sse: &SseState,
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
            // Registered before anything is written to it, so that it counts
            // towards the caps and is queued what is sent from here on.
            let stream = Arc::new(stream);
            let added = sse
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .add_client(&workspace, client_id, &stream);
            let mut writer = &*stream;
            if !added {
                let _ = writer.write_all(&service_unavailable_response());
                let _ = writer.shutdown(std::net::Shutdown::Both);
                return;
            }

            if writer.write_all(&sse_headers_response()).is_ok() && writer.flush().is_ok() {
                // Any review comments that arrived before it connected come first.
                write_queued(sse, &workspace, client_id, writer);
            } else {
                sse.lock().unwrap_or_else(|e| e.into_inner()).remove_client(&workspace, client_id);
            }
            deliver_queued(sse, &workspace);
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
            // Acknowledge ONLY after the monitor store accepts the draft.
            if callback(workspace, draft) {
                let _ = stream.write_all(&ok_response("accepted"));
            } else {
                let _ = stream.write_all(&not_found_response());
            }
            let _ = stream.flush();
            let _ = stream.shutdown(std::net::Shutdown::Both);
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
        let mode = meta.mode() & 0o7777;
        // Refuse group/world-writable non-sticky directories where another local
        // user could unlink and replace `pr-channel.sock`.
        if (mode & 0o022) != 0 && (mode & 0o1000) == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "Refusing to bind socket in group/world-writable directory {} (mode {:04o})",
                    parent.display(),
                    mode
                ),
            ));
        }
        return Ok(());
    }
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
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
    fn socket_server_streams_sse_replays_pending_and_checks_draft_acceptance() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths::new(dir.path());
        let sock_path = paths.pr_channel_socket();

        let (tx, rx) = mpsc::channel();
        let server = PrSocketServer::start(sock_path.clone(), move |ws, draft| {
            if ws == "/Users/alice/repo/ws" {
                let _ = tx.send((ws, draft));
                true
            } else {
                false
            }
        })
        .unwrap();

        let mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let workspace = "/Users/alice/repo/ws";
        let encoded = percent_encode_segment(workspace);

        // 0. Send an event BEFORE any subscriber connects -> buffered and replayed on connect!
        server.send_event(workspace, "new_comment", r#"{"node_id":"QUEUED_1","author":"alice"}"#);

        // 1. Connect SSE client and verify it immediately receives the buffered event.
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

        let mut ev0 = String::new();
        let mut data0 = String::new();
        let mut blank0 = String::new();
        reader.read_line(&mut ev0).unwrap();
        reader.read_line(&mut data0).unwrap();
        reader.read_line(&mut blank0).unwrap();
        assert_eq!(ev0, "event: new_comment\n");
        assert_eq!(data0, "data: {\"node_id\":\"QUEUED_1\",\"author\":\"alice\"}\n");
        assert_eq!(blank0, "\n");

        let deadline = Instant::now() + Duration::from_secs(2);
        while !server.has_clients(workspace) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(server.has_clients(workspace));

        // 2. Push a live event and read it on the SSE stream.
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

        // Closing the SSE client gets reaped automatically.
        drop(reader);
        let deadline = Instant::now() + Duration::from_secs(2);
        while server.has_clients(workspace) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!server.has_clients(workspace));

        // 3. POST a draft for an active workspace -> 200 OK + callback receipt.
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

        // 4. POST for a non-monitored workspace (callback returns false) -> 404 Not Found.
        let unmonitored = percent_encode_segment("/Users/alice/repo/stopped");
        let mut rejected = UnixStream::connect(&sock_path).unwrap();
        rejected.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        write!(
            rejected,
            "POST /workspace/{unmonitored}/draft HTTP/1.1\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
        let mut rej_resp = String::new();
        rejected.read_to_string(&mut rej_resp).unwrap();
        assert!(rej_resp.starts_with("HTTP/1.1 404 Not Found\r\n"));

        // 5. Invalid JSON POST returns 404.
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

    /// Larger than a Unix socket's buffers, so that writing it blocks until the
    /// other end reads. That holds a writer in place while a test does
    /// something else.
    const TOO_LARGE_TO_BUFFER: usize = 4 * 1024 * 1024;

    /// Longer than the server waits for a subscriber that does not read.
    const PATIENCE: Duration = Duration::from_secs(2 * SSE_WRITE_TIMEOUT.as_secs());

    fn subscribe(sock_path: &Path, workspace: &str) -> BufReader<UnixStream> {
        let mut stream = UnixStream::connect(sock_path).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        let encoded = percent_encode_segment(workspace);
        write!(stream, "GET /workspace/{encoded}/events HTTP/1.1\r\n\r\n").unwrap();
        BufReader::new(stream)
    }

    fn read_headers(reader: &mut BufReader<UnixStream>) {
        let mut line = String::new();
        while line != "\r\n" {
            line.clear();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0, "closed before the headers ended");
        }
    }

    /// The data of the next event, or an error if none comes.
    fn next_event(reader: &mut BufReader<UnixStream>) -> std::io::Result<String> {
        let mut lines = [const { String::new() }; 3];
        for line in &mut lines {
            reader.read_line(line)?;
        }
        let [event, data, blank] = lines;
        assert_eq!((event.as_str(), blank.as_str()), ("event: new_comment\n", "\n"));
        let payload = data.strip_prefix("data: ").and_then(|data| data.strip_suffix('\n'));
        Ok(payload.expect("one line of data").to_owned())
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting until {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn an_event_sent_while_queued_ones_are_replayed_reaches_the_same_subscriber() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = crate::config::Paths::new(dir.path()).pr_channel_socket();
        let server = PrSocketServer::start(sock_path.clone(), |_, _| true).unwrap();
        let workspace = "/Users/alice/repo/ws";

        let first = "1".repeat(TOO_LARGE_TO_BUFFER);
        server.send_event(workspace, "new_comment", &first);
        let mut reader = subscribe(&sock_path, workspace);
        // The replay has begun, and cannot end before the first event is read.
        wait_until("the queued event is taken", || {
            !server.sse.lock().unwrap().pending.contains_key(workspace)
        });
        server.send_event(workspace, "new_comment", "second");
        server.send_event(workspace, "new_comment", "third");

        read_headers(&mut reader);
        assert!(next_event(&mut reader).unwrap() == first);
        assert_eq!(next_event(&mut reader).unwrap(), "second");
        assert_eq!(next_event(&mut reader).unwrap(), "third");

        // From here on it is sent events as they come.
        wait_until("nothing is queued for the subscriber", || {
            server.sse.lock().unwrap().clients[workspace][0].is_idle()
        });
        server.send_event(workspace, "new_comment", "fourth");
        assert_eq!(next_event(&mut reader).unwrap(), "fourth");
        server.stop_and_wait();
    }

    #[test]
    fn an_event_whose_subscriber_goes_away_reaches_one_that_connected_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = crate::config::Paths::new(dir.path()).pr_channel_socket();
        let server = PrSocketServer::start(sock_path.clone(), |_, _| true).unwrap();
        let workspace = "/Users/alice/repo/ws";

        let mut leaving = subscribe(&sock_path, workspace);
        read_headers(&mut leaving);
        wait_until("the first subscriber is registered", || server.has_clients(workspace));

        let event = "1".repeat(TOO_LARGE_TO_BUFFER);
        std::thread::scope(|scope| {
            let sending = scope.spawn(|| server.send_event(workspace, "new_comment", &event));
            // Part of the event has come, so whom to send it to is settled.
            let mut line = String::new();
            leaving.read_line(&mut line).unwrap();
            assert_eq!(line, "event: new_comment\n");

            let mut staying = subscribe(&sock_path, workspace);
            read_headers(&mut staying);
            wait_until("the second subscriber is registered", || {
                server.sse.lock().unwrap().clients[workspace].len() == 2
            });
            // Closed, not shut down: that would not wake a write under way.
            drop(leaving);

            assert!(next_event(&mut staying).unwrap() == event);
            sending.join().unwrap();
        });
        assert!(server.sse.lock().unwrap().pending.is_empty());
        server.stop_and_wait();
    }

    #[test]
    fn events_a_subscriber_did_not_stay_for_wait_in_order_for_the_next_one() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = crate::config::Paths::new(dir.path()).pr_channel_socket();
        let server = PrSocketServer::start(sock_path.clone(), |_, _| true).unwrap();
        let workspace = "/Users/alice/repo/ws";

        let first = "1".repeat(TOO_LARGE_TO_BUFFER);
        server.send_event(workspace, "new_comment", &first);
        server.send_event(workspace, "new_comment", "second");
        let leaving = subscribe(&sock_path, workspace);
        wait_until("the queued events are taken", || {
            !server.sse.lock().unwrap().pending.contains_key(workspace)
        });
        server.send_event(workspace, "new_comment", "third");
        drop(leaving);
        wait_until("the unsent events are queued again", || {
            server.sse.lock().unwrap().pending.get(workspace).is_some_and(|queue| queue.len() == 3)
        });

        let mut reader = subscribe(&sock_path, workspace);
        read_headers(&mut reader);
        assert!(next_event(&mut reader).unwrap() == first);
        assert_eq!(next_event(&mut reader).unwrap(), "second");
        assert_eq!(next_event(&mut reader).unwrap(), "third");
        server.stop_and_wait();
    }

    #[test]
    fn events_a_subscriber_did_not_stay_for_reach_one_that_is_connected_already() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = crate::config::Paths::new(dir.path()).pr_channel_socket();
        let server = PrSocketServer::start(sock_path.clone(), |_, _| true).unwrap();
        let workspace = "/Users/alice/repo/ws";

        let first = "1".repeat(TOO_LARGE_TO_BUFFER);
        server.send_event(workspace, "new_comment", &first);
        server.send_event(workspace, "new_comment", "second");
        let leaving = subscribe(&sock_path, workspace);
        wait_until("the queued events are taken", || {
            !server.sse.lock().unwrap().pending.contains_key(workspace)
        });
        let mut staying = subscribe(&sock_path, workspace);
        read_headers(&mut staying);
        server.send_event(workspace, "new_comment", "third");
        assert_eq!(next_event(&mut staying).unwrap(), "third");
        drop(leaving);

        // Not the third again, though the one that left was not sent it.
        assert!(next_event(&mut staying).unwrap() == first);
        assert_eq!(next_event(&mut staying).unwrap(), "second");
        server.send_event(workspace, "new_comment", "fourth");
        assert_eq!(next_event(&mut staying).unwrap(), "fourth");
        server.stop_and_wait();
    }

    #[test]
    fn an_event_reaches_every_subscriber_once_also_one_still_being_sent_queued_ones() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = crate::config::Paths::new(dir.path()).pr_channel_socket();
        let server = PrSocketServer::start(sock_path.clone(), |_, _| true).unwrap();
        let workspace = "/Users/alice/repo/ws";

        let first = "1".repeat(TOO_LARGE_TO_BUFFER);
        server.send_event(workspace, "new_comment", &first);
        let mut replaying = subscribe(&sock_path, workspace);
        wait_until("the queued event is taken", || {
            !server.sse.lock().unwrap().pending.contains_key(workspace)
        });
        let mut other = subscribe(&sock_path, workspace);
        read_headers(&mut other);

        // The one that does not read yet holds up neither this nor the other.
        server.send_event(workspace, "new_comment", "second");
        assert_eq!(next_event(&mut other).unwrap(), "second");

        read_headers(&mut replaying);
        assert!(next_event(&mut replaying).unwrap() == first);
        assert_eq!(next_event(&mut replaying).unwrap(), "second");
        server.stop_and_wait();
    }

    #[test]
    fn a_subscriber_still_being_sent_queued_events_counts_towards_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = crate::config::Paths::new(dir.path()).pr_channel_socket();
        let server = PrSocketServer::start(sock_path.clone(), |_, _| true).unwrap();
        let workspace = "/Users/alice/repo/ws";

        server.send_event(workspace, "new_comment", &"1".repeat(TOO_LARGE_TO_BUFFER));
        let _replaying = subscribe(&sock_path, workspace);
        wait_until("the queued event is taken", || {
            !server.sse.lock().unwrap().pending.contains_key(workspace)
        });

        let mut others = Vec::new();
        let statuses: Vec<String> = (0..MAX_SSE_CLIENTS_PER_WORKSPACE)
            .map(|_| {
                let mut reader = subscribe(&sock_path, workspace);
                let mut status = String::new();
                reader.read_line(&mut status).unwrap();
                others.push(reader);
                status
            })
            .collect();
        let (refused, accepted) = statuses.split_last().unwrap();
        assert!(accepted.iter().all(|s| s == "HTTP/1.1 200 OK\r\n"), "{statuses:?}");
        assert!(refused.starts_with("HTTP/1.1 503 "), "{statuses:?}");
        server.stop_and_wait();
    }

    #[test]
    fn the_newest_events_are_kept_in_order_when_two_subscribers_go_away() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = crate::config::Paths::new(dir.path()).pr_channel_socket();
        let server = PrSocketServer::start(sock_path.clone(), |_, _| true).unwrap();
        let workspace = "/Users/alice/repo/ws";

        // One more than is kept, the first and the last too large to buffer.
        let last = MAX_PENDING_EVENTS_PER_WORKSPACE + 1;
        let data = |n: usize| {
            let padding = if n == 1 || n == last { TOO_LARGE_TO_BUFFER } else { 0 };
            format!("{n}{}", " ".repeat(padding))
        };
        (1..last).for_each(|n| server.send_event(workspace, "new_comment", &data(n)));
        let first_leaving = subscribe(&sock_path, workspace);
        wait_until("the queued events are taken", || {
            !server.sse.lock().unwrap().pending.contains_key(workspace)
        });
        server.send_event(workspace, "new_comment", &data(last));
        let mut second_leaving = subscribe(&sock_path, workspace);
        read_headers(&mut second_leaving);

        drop(first_leaving);
        // It is being sent an event, and does not read the rest of it.
        let mut line = String::new();
        second_leaving.read_line(&mut line).unwrap();
        assert_eq!(line, "event: new_comment\n");
        std::thread::sleep(Duration::from_millis(500));
        drop(second_leaving);
        wait_until("the unsent events are queued again", || {
            server.sse.lock().unwrap().pending.contains_key(workspace)
        });
        std::thread::sleep(Duration::from_millis(500));

        let mut reader = subscribe(&sock_path, workspace);
        read_headers(&mut reader);
        for n in 2..=last {
            assert!(next_event(&mut reader).unwrap() == data(n), "event {n} is missing");
        }
        server.stop_and_wait();
    }

    #[test]
    fn events_being_sent_when_the_workspace_is_cleared_are_not_queued_again() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = crate::config::Paths::new(dir.path()).pr_channel_socket();
        let server = PrSocketServer::start(sock_path.clone(), |_, _| true).unwrap();
        let workspace = "/Users/alice/repo/ws";

        server.send_event(workspace, "new_comment", &"1".repeat(TOO_LARGE_TO_BUFFER));
        server.send_event(workspace, "new_comment", "second");
        let leaving = subscribe(&sock_path, workspace);
        wait_until("the queued events are taken", || {
            !server.sse.lock().unwrap().pending.contains_key(workspace)
        });
        server.clear_workspace(workspace);
        assert!(!server.has_clients(workspace));
        drop(leaving);
        // Each connection's thread holds the registry. Without one there are
        // the server's own and the two of its accept thread.
        wait_until("the connection is done with", || Arc::strong_count(&server.sse) == 3);

        assert!(server.sse.lock().unwrap().pending.is_empty());
        server.stop_and_wait();
    }

    #[test]
    fn an_event_is_sent_only_if_it_is_still_wanted_once_the_registry_is_locked() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = crate::config::Paths::new(dir.path()).pr_channel_socket();
        let server = PrSocketServer::start(sock_path.clone(), |_, _| true).unwrap();
        let workspace = "/Users/alice/repo/ws";

        for (data, wanted) in [("unwanted", false), ("wanted", true)] {
            server.send_event_if(workspace, "new_comment", data, || {
                assert!(server.sse.try_lock().is_err(), "a clear could come in between");
                wanted
            });
        }
        let mut reader = subscribe(&sock_path, workspace);
        read_headers(&mut reader);
        assert_eq!(next_event(&mut reader).unwrap(), "wanted");
        server.stop_and_wait();
    }

    #[test]
    fn socket_server_refuses_group_or_world_writable_parent_dir() {
        let dir = tempfile::tempdir().unwrap();
        let bad_parent = dir.path().join("open-dir");
        std::fs::create_dir(&bad_parent).unwrap();
        std::fs::set_permissions(&bad_parent, std::fs::Permissions::from_mode(0o777)).unwrap();
        let sock = bad_parent.join("pr-channel.sock");

        let err = PrSocketServer::start(sock, |_, _| true).err().expect("must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    }
}
