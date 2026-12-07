//! `tempest-pr` MCP channel server for pull request review comment handling.
//!
//! Ported from tempest2's `src/bun/hooks/tempest-channel.ts`.
//! Runs as an MCP stdio server (`tempest pr-channel`), receives `new_comment`
//! SSE events from Tempest's `pr-channel.sock` Unix socket, forwards them as
//! `notifications/claude/channel` notifications, and exposes the `submit_draft`
//! tool for the agent to submit draft replies for human approval.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::{Paths, home_dir};

use super::monitor::DraftPostBody;
use super::socket_server::percent_encode_segment;

pub const SERVER_NAME: &str = "tempest-pr";
pub const SERVER_VERSION: &str = "0.0.1";
pub const PROTOCOL_VERSION: &str = "2024-11-05";
pub const DEFAULT_RECONNECT_DELAY: Duration = Duration::from_secs(5);

const MAX_STDIO_BUFFER_BYTES: usize = 4 * 1024 * 1024;
const MAX_SSE_BUFFER_BYTES: usize = 2 * 1024 * 1024;
const MAX_PENDING_SSE_EVENTS: usize = 256;
const POST_IO_TIMEOUT: Duration = Duration::from_secs(10);

pub const INSTRUCTIONS: &str = r#"You are monitoring a pull request for review comments. Events arrive as <channel source="tempest-pr"> containing PR review comments from code reviewers.

When you receive a review comment:
1. Read and assess the comment: does it request a code change, ask a question, or make a suggestion you disagree with?
2. If a code change is warranted:
   a. Ensure clean repo state. For jj: check if the current change is empty and unnamed with `jj status`; if not, run `jj new`. For git: ensure the working directory is clean with `git status`.
   b. Implement the fix.
   c. Commit with a descriptive message. For jj: `jj describe -m "message"`. For git: `git add <files> && git commit -m "message"`.
   d. Get the commit ref. For jj: `jj log -r @ --no-graph -T change_id`. For git: `git rev-parse HEAD`.
   e. Call submit_draft with has_code_change: true and the commit_ref.
3. If it's a question: call submit_draft with has_code_change: false and a reply that answers the question.
4. If you disagree with the suggestion: call submit_draft with has_code_change: false and a reply explaining why the current approach is correct.

IMPORTANT: Never push code or post replies to GitHub directly. Always use submit_draft."#;

/// Definition of the `submit_draft` MCP tool, matching tempest2's schema.
pub fn submit_draft_tool() -> Value {
    json!({
        "name": "submit_draft",
        "description": "Submit a draft reply to a PR review comment for human approval. The reply will NOT be posted until approved.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "node_id": {
                    "type": "string",
                    "description": "GitHub node_id of the comment being replied to (from the channel event)"
                },
                "reply_text": {
                    "type": "string",
                    "description": "The drafted reply text"
                },
                "has_code_change": {
                    "type": "boolean",
                    "description": "Whether you made a commit for this"
                },
                "commit_description": {
                    "type": "string",
                    "description": "What you changed and why (only if has_code_change is true)"
                },
                "commit_ref": {
                    "type": "string",
                    "description": "The jj change-id or git SHA of the commit (only if has_code_change is true)"
                }
            },
            "required": ["node_id", "reply_text", "has_code_change"]
        }
    })
}

// --- Framing & JSON-RPC helpers ---

/// Stdio framing mode: defaults to `Content-Length` (tempest2 contract) and
/// switches to newline-delimited JSON if the client sends bare JSON lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Framing {
    ContentLength = 0,
    NewlineDelimited = 1,
}

impl Framing {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::NewlineDelimited,
            _ => Self::ContentLength,
        }
    }
}

/// Format a JSON-RPC message using `Content-Length` stdio framing.
pub fn frame_message(msg: &Value) -> Vec<u8> {
    let body = serde_json::to_string(msg).expect("json-rpc serializes");
    format!("Content-Length: {}\r\n\r\n{body}", body.len()).into_bytes()
}

pub fn write_message<W: Write>(
    writer: &mut W,
    msg: &Value,
    framing: Framing,
) -> std::io::Result<()> {
    match framing {
        Framing::ContentLength => {
            writer.write_all(&frame_message(msg))?;
        }
        Framing::NewlineDelimited => {
            let mut body = serde_json::to_string(msg).expect("json-rpc serializes");
            body.push('\n');
            writer.write_all(body.as_bytes())?;
        }
    }
    writer.flush()
}

pub fn response_value(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

pub fn error_value(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

pub fn notification_value(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "method": method, "params": params })
}

/// Parse complete `Content-Length`-framed messages from `buffer` using byte
/// lengths (UTF-8 / emoji safe). Returns parsed bodies and the unconsumed tail.
pub fn parse_content_length_frames(buffer: &[u8]) -> (Vec<String>, Vec<u8>) {
    let mut messages = Vec::new();
    let mut offset = 0;

    while offset < buffer.len() {
        let slice = &buffer[offset..];
        let Some(rel_end) = slice.windows(4).position(|w| w == b"\r\n\r\n") else {
            break;
        };
        let header_end = offset + rel_end;
        let header = String::from_utf8_lossy(&buffer[offset..header_end]);
        let content_length = header.split("\r\n").find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        });
        let Some(len) = content_length else {
            // Malformed header — skip past it and keep scanning.
            offset = header_end + 4;
            continue;
        };
        let body_start = header_end + 4;
        let Some(body_end) = body_start.checked_add(len) else {
            offset = header_end + 4;
            continue;
        };
        if buffer.len() < body_end {
            break;
        }
        let body = String::from_utf8_lossy(&buffer[body_start..body_end]).into_owned();
        messages.push(body);
        offset = body_end;
    }

    (messages, buffer[offset..].to_vec())
}

/// Extract either `Content-Length`-framed messages or newline-delimited JSON
/// messages from `buffer`, updating `framing` when a bare JSON line arrives.
fn drain_stdio_messages(buffer: &mut Vec<u8>, framing: &AtomicU8) -> Vec<String> {
    let mut messages = Vec::new();
    loop {
        let first_non_ws = buffer.iter().position(|b| !b.is_ascii_whitespace());
        let Some(pos) = first_non_ws else {
            buffer.clear();
            break;
        };
        if buffer[pos] == b'{' {
            let Some(nl_rel) = buffer[pos..].iter().position(|&b| b == b'\n') else {
                break;
            };
            let line_end = pos + nl_rel;
            let raw = &buffer[pos..line_end];
            let trimmed = raw.strip_suffix(b"\r").unwrap_or(raw);
            if !trimmed.is_empty() {
                framing.store(Framing::NewlineDelimited as u8, Ordering::Release);
                messages.push(String::from_utf8_lossy(trimmed).into_owned());
            }
            buffer.drain(..=line_end);
        } else {
            if pos > 0 {
                buffer.drain(..pos);
            }
            let (parsed, remainder) = parse_content_length_frames(buffer);
            let consumed = buffer.len() - remainder.len();
            if consumed == 0 {
                break;
            }
            if !parsed.is_empty() {
                framing.store(Framing::ContentLength as u8, Ordering::Release);
                messages.extend(parsed);
            }
            *buffer = remainder;
        }
    }
    messages
}

// --- SSE parsing (`tempest-channel.ts`) ---

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SseEvent {
    pub event_type: String,
    pub data: String,
}

/// Strip HTTP response headers from a string buffer.
pub fn skip_http_headers(buffer: &str) -> (&str, bool) {
    match buffer.find("\r\n\r\n") {
        Some(idx) => (&buffer[idx + 4..], true),
        None => (buffer, false),
    }
}

/// Strip HTTP response headers from a raw byte buffer so incomplete multibyte
/// UTF-8 sequences in the body are never decoded prematurely.
fn skip_http_headers_bytes(buffer: &mut Vec<u8>) -> bool {
    let Some(idx) = buffer.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    buffer.drain(..idx + 4);
    true
}

/// Drain complete `\n\n`-delimited SSE event blocks from a raw byte buffer,
/// decoding UTF-8 only on complete event frames so multibyte characters split
/// across socket reads are preserved intact.
pub fn drain_sse_bytes(buffer: &mut Vec<u8>) -> Vec<SseEvent> {
    let mut events = Vec::new();
    while let Some(rel) = find_sse_event_delimiter(buffer) {
        let (block_end, drain_len) = rel;
        let block = String::from_utf8_lossy(&buffer[..block_end]).into_owned();
        buffer.drain(..drain_len);
        if let Some(ev) = parse_sse_block(&block) {
            events.push(ev);
        }
    }
    events
}

fn find_sse_event_delimiter(buf: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i + 1 < buf.len() {
        if buf[i] == b'\n' && buf[i + 1] == b'\n' {
            return Some((i, i + 2));
        }
        if i + 3 < buf.len() && &buf[i..i + 4] == b"\r\n\r\n" {
            return Some((i, i + 4));
        }
        i += 1;
    }
    None
}

fn parse_sse_block(part: &str) -> Option<SseEvent> {
    if part.trim().is_empty() {
        return None;
    }
    let mut event_type = String::new();
    let mut event_data = String::new();
    for raw_line in part.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(ty) = line.strip_prefix("event: ") {
            event_type = ty.to_owned();
        } else if let Some(data) = line.strip_prefix("data: ") {
            if !event_data.is_empty() {
                event_data.push('\n');
            }
            event_data.push_str(data);
        }
    }
    (!event_type.is_empty() && !event_data.is_empty())
        .then_some(SseEvent { event_type, data: event_data })
}

/// Parse complete SSE events from `buffer`. Handles multi-line `data:` fields
/// per the SSE spec and returns any incomplete trailing data as remainder.
pub fn parse_sse_buffer(buffer: &str) -> (Vec<SseEvent>, String) {
    let mut parts: Vec<&str> = buffer.split("\n\n").collect();
    let remainder = parts.pop().unwrap_or("").to_owned();
    let mut events = Vec::new();

    for part in parts {
        if let Some(ev) = parse_sse_block(part) {
            events.push(ev);
        }
    }

    (events, remainder)
}

/// Convert an SSE event payload into the `notifications/claude/channel`
/// JSON-RPC notification, matching tempest2's `forwardToChannel`.
pub fn format_channel_notification(event_type: &str, data: &str) -> Result<Value, String> {
    let parsed: Value =
        serde_json::from_str(data).map_err(|err| format!("Failed to parse event JSON: {err}"))?;
    let author = parsed["author"].as_str().unwrap_or("unknown");
    let body = parsed["body"].as_str().unwrap_or("");
    let path = parsed["path"].as_str().unwrap_or("");
    let node_id = parsed["node_id"].as_str().unwrap_or("");

    let line_str = match parsed.get("line") {
        Some(Value::Number(n)) if n.as_u64() != Some(0) && n.as_i64() != Some(0) => n.to_string(),
        Some(Value::String(s)) if !s.is_empty() && s != "0" => s.clone(),
        _ => String::new(),
    };

    let target = if path.is_empty() { "PR" } else { path };
    let line_suffix = if line_str.is_empty() { String::new() } else { format!(":{line_str}") };
    let content = format!("Review comment from @{author} on {target}{line_suffix}:\n\n{body}");

    Ok(notification_value(
        "notifications/claude/channel",
        json!({
            "content": content,
            "meta": {
                "node_id": node_id,
                "author": author,
                "path": path,
                "line": line_str,
                "event_type": event_type,
            }
        }),
    ))
}

// --- JSON-RPC Request Handler ---

/// Handle one incoming JSON-RPC request or notification.
/// Returns `Some(response_value)` when a reply should be sent, or `None` for notifications.
pub fn handle_request<F>(
    id: Option<Value>,
    method: &str,
    params: &Value,
    mut post_draft_fn: F,
) -> Option<Value>
where
    F: FnMut(&DraftPostBody) -> Result<(), String>,
{
    let reply_id = || id.clone().unwrap_or(Value::Null);
    match method {
        "initialize" => Some(response_value(
            reply_id(),
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {
                    "experimental": { "claude/channel": {} },
                    "tools": {}
                },
                "serverInfo": {
                    "name": SERVER_NAME,
                    "version": SERVER_VERSION
                },
                "instructions": INSTRUCTIONS
            }),
        )),
        "initialized" | "notifications/initialized" => None,
        "tools/list" => Some(response_value(reply_id(), json!({ "tools": [submit_draft_tool()] }))),
        "tools/call" => {
            let tool_name = params["name"].as_str().unwrap_or("");
            if tool_name == "submit_draft" {
                let args = &params["arguments"];
                match parse_submit_draft_args(args).and_then(|draft| post_draft_fn(&draft)) {
                    Ok(()) => Some(response_value(
                        reply_id(),
                        json!({
                            "content": [{
                                "type": "text",
                                "text": "Draft submitted for review. It will be posted after human approval."
                            }]
                        }),
                    )),
                    Err(err) => Some(response_value(
                        reply_id(),
                        json!({
                            "content": [{
                                "type": "text",
                                "text": format!("Failed to submit draft: {err}")
                            }],
                            "isError": true
                        }),
                    )),
                }
            } else {
                Some(error_value(reply_id(), -32601, &format!("Unknown tool: {tool_name}")))
            }
        }
        "ping" => Some(response_value(reply_id(), json!({}))),
        _ => match id {
            Some(id) if !id.is_null() => {
                Some(error_value(id, -32601, &format!("Method not found: {method}")))
            }
            _ => None,
        },
    }
}

fn parse_submit_draft_args(args: &Value) -> Result<DraftPostBody, String> {
    let node_id = args["node_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required argument: node_id".to_owned())?
        .to_owned();
    let reply_text = args["reply_text"]
        .as_str()
        .ok_or_else(|| "Missing required argument: reply_text".to_owned())?
        .to_owned();
    let has_code_change = args["has_code_change"]
        .as_bool()
        .ok_or_else(|| "Missing required argument: has_code_change".to_owned())?;
    let commit_description = args["commit_description"].as_str().map(str::to_owned);
    let commit_ref = args["commit_ref"].as_str().map(str::to_owned);
    Ok(DraftPostBody { node_id, reply_text, has_code_change, commit_description, commit_ref })
}

// --- Unix socket client ---

/// Resolve `(socket_path, workspace)` from environment variables, matching
/// tempest2's `TEMPEST_SOCKET_PATH` (with `~` expansion) and `TEMPEST_WORKSPACE`.
pub fn resolve_env(paths: &Paths) -> (PathBuf, String) {
    resolve_env_with(paths, &|name| std::env::var(name).ok())
}

pub fn resolve_env_with(paths: &Paths, env: &dyn Fn(&str) -> Option<String>) -> (PathBuf, String) {
    let socket = match env("TEMPEST_SOCKET_PATH").filter(|s| !s.trim().is_empty()) {
        Some(raw) => expand_tilde(&raw),
        None => paths.pr_channel_socket(),
    };
    let workspace = env("TEMPEST_WORKSPACE")
        .filter(|s| !s.trim().is_empty())
        .or_else(|| env("TEMPEST_WORKTREE_PATH").filter(|s| !s.trim().is_empty()))
        .or_else(|| env("TEMPEST_WORKSPACE_PATH").filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| "default".to_owned());
    (socket, workspace)
}

fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        return home_dir();
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(path)
}

/// POST a draft reply to `pr-channel.sock`, verifying that the server peer
/// belongs to the current user.
pub fn post_draft(
    socket_path: &Path,
    workspace: &str,
    draft: &DraftPostBody,
) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::net::UnixStream;

        let body = serde_json::to_string(&json!({
            "node_id": draft.node_id,
            "reply_text": draft.reply_text,
            "has_code_change": draft.has_code_change,
            "commit_description": draft.commit_description,
            "commit_ref": draft.commit_ref,
        }))
        .map_err(|err| err.to_string())?;
        let segment = percent_encode_segment(workspace);
        let request = format!(
            "POST /workspace/{segment}/draft HTTP/1.1\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{body}",
            body.len()
        );

        let mut stream = UnixStream::connect(socket_path).map_err(|err| err.to_string())?;
        if !super::socket_server::peer_is_current_user(&stream) {
            return Err("Refused socket owned by another user".to_owned());
        }
        let _ = stream.set_read_timeout(Some(POST_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(POST_IO_TIMEOUT));
        stream.write_all(request.as_bytes()).map_err(|err| err.to_string())?;
        stream.flush().map_err(|err| err.to_string())?;

        let mut response = String::new();
        stream.read_to_string(&mut response).map_err(|err| err.to_string())?;
        let status_line = response.split("\r\n").next().unwrap_or("");
        if status_line.contains("200") {
            Ok(())
        } else {
            Err(format!("Server responded: {status_line}"))
        }
    }

    #[cfg(not(unix))]
    {
        let _ = (socket_path, workspace, draft);
        Err("pr-channel.sock requires Unix domain sockets".to_owned())
    }
}

/// Shared outbound channel state: queues SSE events arriving before the MCP
/// client finishes initialization so notifications never precede `initialize`
/// or emit the wrong stdio framing.
struct OutboundGate<W> {
    writer: W,
    initialized: bool,
    queued: VecDeque<SseEvent>,
}

impl<W: Write> OutboundGate<W> {
    fn new(writer: W) -> Self {
        Self { writer, initialized: false, queued: VecDeque::new() }
    }

    fn write_reply(&mut self, msg: &Value, framing: Framing) -> std::io::Result<()> {
        write_message(&mut self.writer, msg, framing)
    }

    fn mark_initialized_and_flush(&mut self, framing: Framing) -> std::io::Result<()> {
        self.initialized = true;
        while let Some(event) = self.queued.pop_front() {
            match format_channel_notification(&event.event_type, &event.data) {
                Ok(notif) => write_message(&mut self.writer, &notif, framing)?,
                Err(err) => eprintln!("tempest-pr: {err}"),
            }
        }
        Ok(())
    }

    fn emit_or_queue_sse(&mut self, event: SseEvent, framing: Framing) -> std::io::Result<()> {
        if !self.initialized {
            while self.queued.len() >= MAX_PENDING_SSE_EVENTS {
                self.queued.pop_front();
            }
            self.queued.push_back(event);
            return Ok(());
        }
        match format_channel_notification(&event.event_type, &event.data) {
            Ok(notif) => write_message(&mut self.writer, &notif, framing),
            Err(err) => {
                eprintln!("tempest-pr: {err}");
                Ok(())
            }
        }
    }
}

/// Run the full `tempest-pr` MCP channel server over `stdin`/`stdout`,
/// streaming SSE events from `socket_path` in the background and reconnecting
/// on disconnect until `stdin` closes.
pub fn serve<R, W>(
    stdin: R,
    stdout: W,
    socket_path: PathBuf,
    workspace: String,
    reconnect_delay: Duration,
) -> std::io::Result<()>
where
    R: Read,
    W: Write + Send + 'static,
{
    let gate = Arc::new(Mutex::new(OutboundGate::new(stdout)));
    let framing = Arc::new(AtomicU8::new(Framing::ContentLength as u8));
    let shutdown = Arc::new(AtomicBool::new(false));

    let sse_gate = gate.clone();
    let sse_framing = framing.clone();
    let sse_shutdown = shutdown.clone();
    let sse_socket = socket_path.clone();
    let sse_workspace = workspace.clone();
    let sse_handle =
        std::thread::Builder::new().name("tempest-pr-channel-sse".into()).spawn(move || {
            sse_reconnect_loop(
                &sse_socket,
                &sse_workspace,
                &sse_gate,
                &sse_framing,
                &sse_shutdown,
                reconnect_delay,
            );
        })?;

    let result = run_stdio_loop(stdin, &gate, &framing, &socket_path, &workspace);
    shutdown.store(true, Ordering::Release);
    let _ = sse_handle.join();
    result
}

fn run_stdio_loop<R, W>(
    mut stdin: R,
    gate: &Arc<Mutex<OutboundGate<W>>>,
    framing: &Arc<AtomicU8>,
    socket_path: &Path,
    workspace: &str,
) -> std::io::Result<()>
where
    R: Read,
    W: Write,
{
    let mut pending = Vec::new();
    let mut chunk = [0u8; 4096];

    loop {
        let n = match stdin.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        pending.extend_from_slice(&chunk[..n]);
        if pending.len() > MAX_STDIO_BUFFER_BYTES {
            eprintln!("tempest-pr: stdio buffer exceeded limit, dropping malformed input");
            pending.clear();
            continue;
        }
        let messages = drain_stdio_messages(&mut pending, framing);
        for body in messages {
            let Ok(msg) = serde_json::from_str::<Value>(&body) else {
                eprintln!("tempest-pr: failed to parse JSON-RPC message");
                continue;
            };
            let Some(method) = msg["method"].as_str() else {
                continue;
            };
            let id = msg.get("id").cloned();
            let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
            let reply = handle_request(id, method, &params, |draft| {
                post_draft(socket_path, workspace, draft)
            });
            let mode = Framing::from_u8(framing.load(Ordering::Acquire));
            let mut guard = gate.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(reply) = reply {
                guard.write_reply(&reply, mode)?;
            }
            if matches!(
                method,
                "initialized" | "notifications/initialized" | "tools/list" | "tools/call"
            ) && !guard.initialized
            {
                guard.mark_initialized_and_flush(mode)?;
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn sse_reconnect_loop<W: Write>(
    socket_path: &Path,
    workspace: &str,
    gate: &Arc<Mutex<OutboundGate<W>>>,
    framing: &Arc<AtomicU8>,
    shutdown: &Arc<AtomicBool>,
    reconnect_delay: Duration,
) {
    use std::os::unix::net::UnixStream;

    let segment = percent_encode_segment(workspace);
    let request =
        format!("GET /workspace/{segment}/events HTTP/1.1\r\nAccept: text/event-stream\r\n\r\n");

    while !shutdown.load(Ordering::Acquire) {
        if let Ok(mut stream) = UnixStream::connect(socket_path)
            && super::socket_server::peer_is_current_user(&stream)
        {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
            let _ = stream.set_write_timeout(Some(POST_IO_TIMEOUT));
            if stream.write_all(request.as_bytes()).is_ok() && stream.flush().is_ok() {
                let mut buffer: Vec<u8> = Vec::new();
                let mut headers_parsed = false;
                let mut chunk = [0u8; 4096];

                while !shutdown.load(Ordering::Acquire) {
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            buffer.extend_from_slice(&chunk[..n]);
                            if buffer.len() > MAX_SSE_BUFFER_BYTES {
                                buffer.clear();
                                break;
                            }
                            if !headers_parsed {
                                if !skip_http_headers_bytes(&mut buffer) {
                                    continue;
                                }
                                headers_parsed = true;
                            }
                            let events = drain_sse_bytes(&mut buffer);
                            for event in events {
                                let mode = Framing::from_u8(framing.load(Ordering::Acquire));
                                let mut guard = gate.lock().unwrap_or_else(|e| e.into_inner());
                                if guard.emit_or_queue_sse(event, mode).is_err() {
                                    return;
                                }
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
                            continue;
                        }
                        Err(_) => break,
                    }
                }
            }
        }

        // Deduplicated reconnect backoff, waking promptly on shutdown.
        let step = Duration::from_millis(50);
        let mut waited = Duration::ZERO;
        while waited < reconnect_delay && !shutdown.load(Ordering::Acquire) {
            let sleep_for = (reconnect_delay - waited).min(step);
            std::thread::sleep(sleep_for);
            waited += sleep_for;
        }
    }
}

#[cfg(not(unix))]
fn sse_reconnect_loop<W: Write>(
    _socket_path: &Path,
    _workspace: &str,
    _gate: &Arc<Mutex<OutboundGate<W>>>,
    _framing: &Arc<AtomicU8>,
    _shutdown: &Arc<AtomicBool>,
    _reconnect_delay: Duration,
) {
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::mpsc;

    use crate::pr::socket_server::PrSocketServer;

    use super::*;

    // ============================================================
    // skip_http_headers (ported from tempest-channel.test.ts)
    // ============================================================

    #[test]
    fn skip_http_headers_cases() {
        let (body, found) = skip_http_headers(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\nSSE data here",
        );
        assert!(found);
        assert_eq!(body, "SSE data here");

        let incomplete = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream";
        let (body, found) = skip_http_headers(incomplete);
        assert!(!found);
        assert_eq!(body, incomplete);

        let (body, found) = skip_http_headers("HTTP/1.1 200 OK\r\n\r\n");
        assert!(found);
        assert_eq!(body, "");

        let (body, found) = skip_http_headers("");
        assert!(!found);
        assert_eq!(body, "");
    }

    // ============================================================
    // parse_sse_buffer & byte-level UTF-8 split safety
    // ============================================================

    #[test]
    fn parse_sse_buffer_cases() {
        let (events, rem) =
            parse_sse_buffer("event: new_comment\ndata: {\"author\":\"alice\"}\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, "new_comment");
        assert_eq!(events[0].data, r#"{"author":"alice"}"#);
        assert_eq!(rem, "");

        let (events, rem) = parse_sse_buffer(
            "event: new_comment\ndata: {\"id\":1}\n\nevent: new_comment\ndata: {\"id\":2}\n\n",
        );
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, r#"{"id":1}"#);
        assert_eq!(events[1].data, r#"{"id":2}"#);
        assert_eq!(rem, "");

        let (events, rem) =
            parse_sse_buffer("event: new_comment\ndata: {\"id\":1}\n\nevent: partial");
        assert_eq!(events.len(), 1);
        assert_eq!(rem, "event: partial");

        let (events, _) = parse_sse_buffer(
            "event: message\ndata: line one\ndata: line two\ndata: line three\n\n",
        );
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "line one\nline two\nline three");

        assert!(parse_sse_buffer("data: no type here\n\n").0.is_empty());
        assert!(parse_sse_buffer("event: empty\n\n").0.is_empty());

        let (events, _) = parse_sse_buffer("  \n\nevent: real\ndata: yes\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, "real");

        let (events, rem) = parse_sse_buffer("");
        assert!(events.is_empty());
        assert_eq!(rem, "");

        let incomplete = "event: incomplete\ndata: still waiting";
        let (events, rem) = parse_sse_buffer(incomplete);
        assert!(events.is_empty());
        assert_eq!(rem, incomplete);
    }

    #[test]
    fn drain_sse_bytes_preserves_multibyte_utf8_split_across_reads() {
        let raw = "event: new_comment\ndata: {\"body\":\"hello 🚀 café\"}\n\n".as_bytes();
        // Split right in the middle of the 4-byte rocket emoji.
        let rocket_pos = raw.windows(4).position(|w| w == "🚀".as_bytes()).unwrap();
        let split_at = rocket_pos + 2;

        let mut buf = Vec::new();
        buf.extend_from_slice(&raw[..split_at]);
        assert!(drain_sse_bytes(&mut buf).is_empty());

        buf.extend_from_slice(&raw[split_at..]);
        let events = drain_sse_bytes(&mut buf);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "{\"body\":\"hello 🚀 café\"}");
        assert!(buf.is_empty());
    }

    // ============================================================
    // parse_content_length_frames & framing (ported from tempest-channel.test.ts)
    // ============================================================

    #[test]
    fn parse_content_length_frames_handles_unicode_and_partial() {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "ping",
            "params": { "emoji": "😀" }
        })
        .to_string();
        let framed = format!("Content-Length: {}\r\n\r\n{body}", body.len());

        let (messages, remainder) = parse_content_length_frames(framed.as_bytes());
        assert_eq!(messages, vec![body.clone()]);
        assert!(remainder.is_empty());

        let partial = &framed.as_bytes()[..framed.len() - 2];
        let (messages, remainder) = parse_content_length_frames(partial);
        assert!(messages.is_empty());
        assert_eq!(remainder, partial);
    }

    #[test]
    fn frame_message_declares_exact_utf8_byte_length() {
        let msg = response_value(json!(1), json!({ "emoji": "\u{1F600}" }));
        let raw = frame_message(&msg);
        let text = String::from_utf8(raw).unwrap();
        let (header, body) = text.split_once("\r\n\r\n").unwrap();
        let declared: usize = header.strip_prefix("Content-Length: ").unwrap().parse().unwrap();
        assert_eq!(declared, body.len());

        let parsed: Value = serde_json::from_str(body).unwrap();
        assert_eq!(parsed["jsonrpc"], "2.0");
        assert_eq!(parsed["id"], 1);
    }

    // ============================================================
    // handle_request (ported from tempest-channel.test.ts)
    // ============================================================

    #[test]
    fn handle_request_matches_tempest2_contract() {
        let init = handle_request(Some(json!(1)), "initialize", &json!({}), |_| Ok(())).unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
        assert!(init["result"]["capabilities"]["experimental"]["claude/channel"].is_object());
        assert!(init["result"]["capabilities"]["tools"].is_object());
        assert_eq!(init["result"]["serverInfo"]["name"], "tempest-pr");
        assert_eq!(init["result"]["serverInfo"]["version"], "0.0.1");
        assert!(
            init["result"]["instructions"].as_str().unwrap().contains("monitoring a pull request")
        );

        assert!(handle_request(None, "initialized", &json!({}), |_| Ok(())).is_none());

        let list = handle_request(Some(json!(2)), "tools/list", &json!({}), |_| Ok(())).unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "submit_draft");
        assert_eq!(
            tools[0]["inputSchema"]["required"],
            json!(["node_id", "reply_text", "has_code_change"])
        );

        let unknown_tool =
            handle_request(Some(json!(3)), "tools/call", &json!({ "name": "nonexistent" }), |_| {
                Ok(())
            })
            .unwrap();
        assert_eq!(unknown_tool["error"]["code"], -32601);
        assert!(unknown_tool["error"]["message"].as_str().unwrap().contains("Unknown tool"));

        let ping = handle_request(Some(json!(4)), "ping", &json!({}), |_| Ok(())).unwrap();
        assert_eq!(ping["id"], 4);
        assert_eq!(ping["result"], json!({}));

        let unknown =
            handle_request(Some(json!(5)), "some/unknown/method", &json!({}), |_| Ok(())).unwrap();
        assert_eq!(unknown["error"]["code"], -32601);
        assert!(unknown["error"]["message"].as_str().unwrap().contains("Method not found"));

        assert!(
            handle_request(None, "some/unknown/notification", &json!({}), |_| Ok(())).is_none()
        );
        assert!(
            handle_request(Some(Value::Null), "some/unknown/notification", &json!({}), |_| Ok(()))
                .is_none()
        );
    }

    // ============================================================
    // format_channel_notification (ported from tempest-channel.test.ts)
    // ============================================================

    #[test]
    fn format_channel_notification_cases() {
        let data = json!({
            "node_id": "abc123",
            "author": "reviewer",
            "body": "Please fix the null check",
            "path": "src/main.ts",
            "line": 42
        })
        .to_string();
        let notif = format_channel_notification("new_comment", &data).unwrap();
        assert_eq!(notif["method"], "notifications/claude/channel");
        let content = notif["params"]["content"].as_str().unwrap();
        assert!(content.contains("@reviewer"));
        assert!(content.contains("src/main.ts:42"));
        assert!(content.contains("Please fix the null check"));
        assert_eq!(notif["params"]["meta"]["node_id"], "abc123");
        assert_eq!(notif["params"]["meta"]["author"], "reviewer");
        assert_eq!(notif["params"]["meta"]["path"], "src/main.ts");
        assert_eq!(notif["params"]["meta"]["line"], "42");
        assert_eq!(notif["params"]["meta"]["event_type"], "new_comment");

        // Missing path defaults to "PR".
        let no_path = json!({ "node_id": "n1", "author": "bob", "body": "Looks good" }).to_string();
        let notif = format_channel_notification("comment", &no_path).unwrap();
        assert!(notif["params"]["content"].as_str().unwrap().contains("on PR"));
        assert_eq!(notif["params"]["meta"]["path"], "");

        // Missing line omits ":line".
        let no_line = json!({
            "node_id": "n2", "author": "alice", "body": "Nice work", "path": "README.md"
        })
        .to_string();
        let notif = format_channel_notification("comment", &no_line).unwrap();
        assert!(notif["params"]["content"].as_str().unwrap().contains("on README.md:\n"));
        assert_eq!(notif["params"]["meta"]["line"], "");

        // Empty object uses safe defaults.
        let empty = format_channel_notification("event", "{}").unwrap();
        assert!(empty["params"]["content"].as_str().unwrap().contains("@unknown"));
        assert!(empty["params"]["content"].as_str().unwrap().contains("on PR"));
        assert_eq!(empty["params"]["meta"]["node_id"], "");
        assert_eq!(empty["params"]["meta"]["author"], "unknown");

        // Invalid JSON returns Err instead of panicking.
        assert!(format_channel_notification("event", "not json").is_err());
    }

    // ============================================================
    // End-to-end channel <-> PrSocketServer round trip
    // ============================================================

    struct SharedWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Pipe reader that lets the test drip framed requests and close cleanly.
    struct ChannelReader {
        rx: mpsc::Receiver<Vec<u8>>,
        buf: Vec<u8>,
        pos: usize,
    }

    impl Read for ChannelReader {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            if self.pos < self.buf.len() {
                let n = out.len().min(self.buf.len() - self.pos);
                out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
                self.pos += n;
                return Ok(n);
            }
            match self.rx.recv() {
                Ok(next) => {
                    self.buf = next;
                    self.pos = 0;
                    self.read(out)
                }
                Err(_) => Ok(0),
            }
        }
    }

    #[test]
    fn end_to_end_sse_forward_and_submit_draft_against_socket_server() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let sock = paths.pr_channel_socket();
        let workspace = "/Users/alice/repo/feature-pr";

        let (draft_tx, draft_rx) = mpsc::channel();
        let server = PrSocketServer::start(sock.clone(), move |ws, draft| {
            let _ = draft_tx.send((ws, draft));
            true
        })
        .unwrap();

        let (stdin_tx, stdin_rx) = mpsc::channel::<Vec<u8>>();
        let out_buf = Arc::new(Mutex::new(Vec::new()));
        let out_writer = SharedWriter(out_buf.clone());

        let sock_for_channel = sock.clone();
        let ws_for_channel = workspace.to_owned();
        let channel_thread = std::thread::spawn(move || {
            serve(
                ChannelReader { rx: stdin_rx, buf: Vec::new(), pos: 0 },
                out_writer,
                sock_for_channel,
                ws_for_channel,
                Duration::from_millis(50),
            )
            .unwrap();
        });

        // Wait for the channel's SSE connection to register.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !server.has_clients(workspace) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(server.has_clients(workspace));

        // 1. Server pushes a `new_comment` SSE event BEFORE initialize -> buffered until initialized.
        server.send_event(
            workspace,
            "new_comment",
            &json!({
                "node_id": "PRRC_77",
                "author": "reviewer",
                "body": "Please rename this variable",
                "path": "src/app.rs",
                "line": 88
            })
            .to_string(),
        );
        std::thread::sleep(Duration::from_millis(50));
        assert!(out_buf.lock().unwrap().is_empty(), "must not emit SSE before MCP initialize");

        // Complete MCP initialize + notifications/initialized using Content-Length framing.
        stdin_tx
            .send(frame_message(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" })))
            .unwrap();
        stdin_tx
            .send(frame_message(
                &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            ))
            .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let notif_msg = loop {
            let snapshot = out_buf.lock().unwrap().clone();
            let (msgs, _) = parse_content_length_frames(&snapshot);
            if msgs.len() >= 2 {
                break msgs[1].clone();
            }
            assert!(std::time::Instant::now() < deadline, "timed out waiting for SSE notification");
            std::thread::sleep(Duration::from_millis(10));
        };
        let notif: Value = serde_json::from_str(&notif_msg).unwrap();
        assert_eq!(notif["method"], "notifications/claude/channel");
        assert!(notif["params"]["content"].as_str().unwrap().contains("@reviewer"));
        assert!(notif["params"]["content"].as_str().unwrap().contains("src/app.rs:88"));
        assert_eq!(notif["params"]["meta"]["node_id"], "PRRC_77");

        // 2. Agent calls `submit_draft` over Content-Length stdio -> PrSocketServer receives draft.
        let call = frame_message(&json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "submit_draft",
                "arguments": {
                    "node_id": "PRRC_77",
                    "reply_text": "Renamed to `active_monitor`.",
                    "has_code_change": true,
                    "commit_description": "Rename variable for clarity",
                    "commit_ref": "cafebabe"
                }
            }
        }));
        stdin_tx.send(call).unwrap();

        let (got_ws, got_draft) = draft_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(got_ws, workspace);
        assert_eq!(got_draft.node_id, "PRRC_77");
        assert_eq!(got_draft.reply_text, "Renamed to `active_monitor`.");
        assert!(got_draft.has_code_change);
        assert_eq!(got_draft.commit_ref.as_deref(), Some("cafebabe"));

        // Close stdin so channel exits cleanly.
        drop(stdin_tx);
        channel_thread.join().unwrap();

        let final_bytes = out_buf.lock().unwrap().clone();
        let (msgs, _) = parse_content_length_frames(&final_bytes);
        assert_eq!(msgs.len(), 3);
        let reply: Value = serde_json::from_str(&msgs[2]).unwrap();
        assert_eq!(reply["id"], 9);
        assert!(
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Draft submitted for review")
        );

        server.stop_and_wait();
    }

    #[test]
    fn pre_initialize_sse_flushes_in_ndjson_for_ndjson_client() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let sock = paths.pr_channel_socket();
        let workspace = "/Users/alice/repo/ndjson-pr";

        let server = PrSocketServer::start(sock.clone(), |_, _| true).unwrap();
        let (stdin_tx, stdin_rx) = mpsc::channel::<Vec<u8>>();
        let out_buf = Arc::new(Mutex::new(Vec::new()));
        let out_writer = SharedWriter(out_buf.clone());

        let sock_bg = sock.clone();
        let ws_bg = workspace.to_owned();
        let handle = std::thread::spawn(move || {
            serve(
                ChannelReader { rx: stdin_rx, buf: Vec::new(), pos: 0 },
                out_writer,
                sock_bg,
                ws_bg,
                Duration::from_millis(50),
            )
            .unwrap();
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !server.has_clients(workspace) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }

        // Send SSE event before client initializes.
        server.send_event(
            workspace,
            "new_comment",
            &json!({ "node_id": "N_NDJSON", "author": "carol", "body": "Check this" }).to_string(),
        );
        std::thread::sleep(Duration::from_millis(50));
        assert!(out_buf.lock().unwrap().is_empty());

        // Client initializes using NDJSON framing.
        stdin_tx
            .send(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}\n".to_vec())
            .unwrap();
        stdin_tx
            .send(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n".to_vec())
            .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let lines = loop {
            let text = String::from_utf8(out_buf.lock().unwrap().clone()).unwrap();
            let ls: Vec<String> = text.lines().map(str::to_owned).collect();
            if ls.len() >= 2 {
                break ls;
            }
            assert!(std::time::Instant::now() < deadline, "timed out waiting for NDJSON flush");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(!lines[0].contains("Content-Length:"));
        assert!(!lines[1].contains("Content-Length:"));
        let init_reply: Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(init_reply["id"], 1);
        let notif: Value = serde_json::from_str(&lines[1]).unwrap();
        assert_eq!(notif["method"], "notifications/claude/channel");
        assert_eq!(notif["params"]["meta"]["node_id"], "N_NDJSON");

        drop(stdin_tx);
        handle.join().unwrap();
        server.stop_and_wait();
    }

    #[test]
    fn stdio_loop_also_accepts_newline_delimited_json_rpc() {
        let req = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n";
        let gate = Arc::new(Mutex::new(OutboundGate::new(Vec::new())));
        let framing = Arc::new(AtomicU8::new(Framing::ContentLength as u8));
        run_stdio_loop(
            Cursor::new(req.as_bytes()),
            &gate,
            &framing,
            Path::new("/nonexistent"),
            "ws",
        )
        .unwrap();

        let written = String::from_utf8(gate.lock().unwrap().writer.clone()).unwrap();
        assert!(written.ends_with('\n'));
        assert!(!written.starts_with("Content-Length:"));
        let parsed: Value = serde_json::from_str(written.trim()).unwrap();
        assert_eq!(parsed["id"], 1);
        assert_eq!(parsed["result"], json!({}));
    }

    #[test]
    fn resolve_env_prefers_tempest_socket_and_workspace() {
        let paths = Paths::new("/data/tempest");
        let (sock, ws) = resolve_env_with(&paths, &|name| match name {
            "TEMPEST_SOCKET_PATH" => Some("~/custom.sock".into()),
            "TEMPEST_WORKSPACE" => Some("/repo/wt".into()),
            _ => None,
        });
        assert_eq!(sock, home_dir().join("custom.sock"));
        assert_eq!(ws, "/repo/wt");

        let (default_sock, default_ws) = resolve_env_with(&paths, &|_| None);
        assert_eq!(default_sock, paths.pr_channel_socket());
        assert_eq!(default_ws, "default");
    }
}
