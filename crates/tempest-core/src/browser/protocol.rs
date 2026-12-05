//! Wire protocol for `browser.sock` (newline-delimited JSON-RPC 2.0) between
//! `tempest-control` (`tempest mcp` / `tempest browser` CLI) and `Tempest.app`.
//!
//! Narrow exception approved in `PLAN.md` Phase 4: carries browser automation
//! requests only, never terminal or general app control.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::console::{ConsoleEntry, ConsoleFilter, FailedRequest};
use super::control::ControlStateKind;

/// Maximum single JSON-RPC line length accepted on `browser.sock` (256 KiB).
pub const MAX_RPC_LINE_BYTES: usize = 256 * 1024;
/// Maximum response line length (16 MiB — accommodates base64 PNG screenshots).
pub const MAX_RPC_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum JSON-encoded byte size for one herdr-core `doc.set` chunk payload
/// (herdr-core caps docs at 1 MiB; keep headroom for RPC envelope overhead).
pub const REMOTE_RPC_MAX_ENCODED_DOC_BYTES: usize = 900 * 1024;
/// Maximum number of chunks allowed for a chunked remote browser RPC response
/// (accommodates up to `MAX_RPC_RESPONSE_BYTES` even with heavy JSON escaping).
pub const REMOTE_RPC_MAX_CHUNKS: usize = 48;
/// Environment variable holding a Tempest-minted per-terminal browser capability.
pub const BROWSER_TOKEN_ENV: &str = "TEMPEST_BROWSER_TOKEN";

/// Signed envelope written to `tempest-brq-<req_id>` on an SSH host core.
///
/// The raw capability secret from `TEMPEST_BROWSER_TOKEN` NEVER leaves the
/// terminal's process environment; `hc` docs only carry the public `grant_id`,
/// the canonical JSON `payload`, and a single-use `HMAC-SHA256` over
/// `"{req_id}\n{payload}"`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignedRemoteRpcEnvelope {
    pub grant_id: String,
    pub mac: String,
    pub payload: String,
}

fn hex_encode_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(raw: &str) -> Option<Vec<u8>> {
    if !raw.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(raw.len() / 2);
    let bytes = raw.as_bytes();
    for pair in bytes.as_chunks::<2>().0 {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Generate a fresh `(grant_id, secret_hex)` capability pair for a remote host
/// terminal using the OS CSPRNG (`ring::rand::SystemRandom`).
pub fn generate_remote_browser_token() -> (String, String) {
    use ring::rand::{SecureRandom as _, SystemRandom};
    let rng = SystemRandom::new();
    let mut id_bytes = [0u8; 8];
    let mut secret_bytes = [0u8; 32];
    if rng.fill(&mut id_bytes).is_err() || rng.fill(&mut secret_bytes).is_err() {
        // Fallback to v4 UUID randomness if OS RNG reports transient error.
        id_bytes.copy_from_slice(&uuid::Uuid::new_v4().as_bytes()[..8]);
        secret_bytes[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        secret_bytes[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    (hex_encode_lower(&id_bytes), hex_encode_lower(&secret_bytes))
}

/// Format `(grant_id, secret_hex)` for `TEMPEST_BROWSER_TOKEN`.
pub fn format_remote_browser_token(grant_id: &str, secret_hex: &str) -> String {
    format!("{grant_id}.{secret_hex}")
}

/// Parse a remote `TEMPEST_BROWSER_TOKEN` (`<16-hex-grant-id>.<64-hex-secret>`).
pub fn parse_remote_browser_token(raw: &str) -> Option<(&str, &str)> {
    let trimmed = raw.trim();
    let (grant_id, secret) = trimmed.split_once('.')?;
    if !is_valid_remote_rpc_id(grant_id) {
        return None;
    }
    if secret.len() != 64 || !secret.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((grant_id, secret))
}

/// Compute `HMAC-SHA256(secret, "{req_id}\n{payload}")` as lowercase hex.
pub fn compute_remote_rpc_mac(secret_hex: &str, req_id: &str, payload: &str) -> String {
    use ring::hmac;
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret_hex.as_bytes());
    let mut ctx = hmac::Context::with_key(&key);
    ctx.update(req_id.as_bytes());
    ctx.update(b"\n");
    ctx.update(payload.as_bytes());
    hex_encode_lower(ctx.sign().as_ref())
}

/// Constant-time verification of `HMAC-SHA256(secret, "{req_id}\n{payload}")`.
pub fn verify_remote_rpc_mac(secret_hex: &str, req_id: &str, payload: &str, mac_hex: &str) -> bool {
    use ring::hmac;
    let Some(tag) = hex_decode(mac_hex) else {
        return false;
    };
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret_hex.as_bytes());
    let mut msg = Vec::with_capacity(req_id.len() + 1 + payload.len());
    msg.extend_from_slice(req_id.as_bytes());
    msg.push(b'\n');
    msg.extend_from_slice(payload.as_bytes());
    hmac::verify(&key, &msg, &tag).is_ok()
}

/// Split `serialized` into UTF-8 chunks such that EVERY chunk's JSON-encoded
/// string representation (`serde_json::to_string(&Value::String(chunk)).len()`)
/// is `<= max_encoded_bytes`, preventing escape-heavy payloads from overflowing
/// `herdr-core`'s 1 MiB document size limit.
pub fn chunk_remote_rpc_json(serialized: &str, max_encoded_bytes: usize) -> Option<Vec<String>> {
    // At least quotes + one worst-case escaped char (`\u0000` = 6 bytes).
    if max_encoded_bytes < 16 || serialized.is_empty() {
        return None;
    }
    let mut chunks = Vec::new();
    let mut cur = String::new();
    let mut cur_encoded_bytes: usize = 2; // opening + closing '"'
    for ch in serialized.chars() {
        let extra = json_escaped_char_len(ch);
        if cur_encoded_bytes + extra > max_encoded_bytes {
            if cur.is_empty() {
                return None;
            }
            chunks.push(std::mem::take(&mut cur));
            if chunks.len() >= REMOTE_RPC_MAX_CHUNKS {
                return None;
            }
            cur_encoded_bytes = 2;
        }
        cur.push(ch);
        cur_encoded_bytes += extra;
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    if chunks.is_empty() || chunks.len() > REMOTE_RPC_MAX_CHUNKS {
        return None;
    }
    Some(chunks)
}

fn json_escaped_char_len(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\x08' | '\x0c' | '\n' | '\r' | '\t' => 2,
        c if (c as u32) < 0x20 => 6, // `\u00XX`
        c => c.len_utf8(),
    }
}

/// Validate a remote browser RPC request id (strictly 16 lowercase hex chars).
pub fn is_valid_remote_rpc_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Format `tempest.browser-rpc` terminal label value (`<counter>:<16-hex-id>`).
pub fn format_remote_rpc_label(counter: u64, req_id: &str) -> Option<String> {
    is_valid_remote_rpc_id(req_id).then(|| format!("{counter}:{req_id}"))
}

/// Parse `tempest.browser-rpc` terminal label value (`<counter>:<16-hex-id>`).
pub fn parse_remote_rpc_label(raw: &str) -> Option<(u64, String)> {
    let (counter_raw, req_id) = raw.split_once(':')?;
    if counter_raw.is_empty() || !counter_raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let counter: u64 = counter_raw.parse().ok()?;
    is_valid_remote_rpc_id(req_id).then(|| (counter, req_id.to_owned()))
}

pub fn remote_rpc_request_doc(req_id: &str) -> String {
    format!("tempest-brq-{req_id}")
}

pub fn remote_rpc_response_doc(req_id: &str) -> String {
    format!("tempest-brp-{req_id}")
}

pub fn remote_rpc_chunk_doc(req_id: &str, index: usize) -> String {
    format!("tempest-brp-{req_id}-c{index}")
}

/// Default wait timeout in milliseconds (`browser_wait`).
pub const DEFAULT_WAIT_TIMEOUT_MS: u64 = 10_000;
/// Maximum wait timeout in milliseconds (`browser_wait`).
pub const MAX_WAIT_TIMEOUT_MS: u64 = 60_000;

/// Default human handoff timeout in seconds (`browser_request_user`).
pub const DEFAULT_HANDOFF_TIMEOUT_SECS: u64 = 300;
/// Maximum human handoff timeout in seconds (`browser_request_user`).
pub const MAX_HANDOFF_TIMEOUT_SECS: u64 = 1_800;

/// Caller identity sent with every `browser.sock` request so `Tempest.app` can
/// enforce strict worktree scoping and label the driving agent.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserCaller {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Per-terminal or explicit CLI capability token (`TEMPEST_BROWSER_TOKEN`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_token: Option<String>,
    /// True when invoked through `tempest mcp` (enforces `mcpTools` config).
    #[serde(default)]
    pub via_mcp: bool,
}

impl std::fmt::Debug for BrowserCaller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserCaller")
            .field("agent_id", &self.agent_id)
            .field("terminal_id", &self.terminal_id)
            .field("agent_kind", &self.agent_kind)
            .field("worktree_path", &self.worktree_path)
            .field("cwd", &self.cwd)
            .field("auth_token", &self.auth_token.as_ref().map(|_| "<redacted>"))
            .field("via_mcp", &self.via_mcp)
            .finish()
    }
}

/// JSON-RPC 2.0 request envelope sent over `browser.sock`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcRequest {
    pub jsonrpc: String,
    pub id: Value,
    pub method: String,
    pub caller: BrowserCaller,
    #[serde(default)]
    pub params: Value,
}

impl RpcRequest {
    pub fn new(id: u64, caller: BrowserCaller, call: &BrowserRequest) -> Self {
        let (method, params) = call.to_method_and_params();
        Self {
            jsonrpc: "2.0".to_owned(),
            id: Value::from(id),
            method: method.to_owned(),
            caller,
            params,
        }
    }
}

/// JSON-RPC 2.0 response envelope returned over `browser.sock`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcResponse {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<BrowserError>,
}

impl RpcResponse {
    pub fn ok(id: Value, result: Value) -> Self {
        Self { jsonrpc: "2.0".to_owned(), id, result: Some(result), error: None }
    }

    pub fn err(id: Value, error: BrowserError) -> Self {
        Self { jsonrpc: "2.0".to_owned(), id, result: None, error: Some(error) }
    }
}

/// Structured error returned over `browser.sock`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserError {
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl BrowserError {
    pub fn new(status: u16, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self { status, code: code.into(), message: message.into() }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(400, "invalid_request", message)
    }

    pub fn not_found(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(404, code, message)
    }

    pub fn forbidden(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(403, code, message)
    }

    pub fn conflict(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(409, code, message)
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(408, "timeout", message)
    }
}

/// Rectangular viewport region in CSS pixels for cropped screenshots.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaptureRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Navigation target for `browser_navigate`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum NavigateTarget {
    Url { url: String },
    Back,
    Forward,
    Reload,
}

/// Typed browser automation requests carried over `browser.sock`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum BrowserRequest {
    Tabs {},
    Open {
        url: String,
        #[serde(default)]
        focus: bool,
        #[serde(default)]
        ephemeral: bool,
    },
    Navigate {
        tab_id: String,
        target: NavigateTarget,
    },
    Snapshot {
        tab_id: String,
        #[serde(default)]
        selector: Option<String>,
        #[serde(default)]
        max_depth: Option<u32>,
        #[serde(default)]
        interactive_only: bool,
    },
    Screenshot {
        tab_id: String,
        #[serde(default)]
        element_ref: Option<String>,
        #[serde(default)]
        selector: Option<String>,
        #[serde(default)]
        rect: Option<CaptureRect>,
    },
    Console {
        tab_id: String,
        #[serde(default)]
        level: ConsoleFilter,
        #[serde(default)]
        since: Option<u64>,
        #[serde(default)]
        clear: bool,
    },
    Click {
        tab_id: String,
        #[serde(default)]
        element_ref: Option<String>,
        #[serde(default)]
        selector: Option<String>,
        #[serde(default)]
        x: Option<f64>,
        #[serde(default)]
        y: Option<f64>,
    },
    Type {
        tab_id: String,
        #[serde(default)]
        element_ref: Option<String>,
        #[serde(default)]
        selector: Option<String>,
        text: String,
        #[serde(default)]
        clear: bool,
        #[serde(default)]
        submit: bool,
    },
    Press {
        tab_id: String,
        key: String,
        #[serde(default)]
        element_ref: Option<String>,
    },
    Wait {
        tab_id: String,
        #[serde(default)]
        selector: Option<String>,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        load: bool,
        #[serde(default)]
        network_idle: bool,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    RequestUser {
        tab_id: String,
        reason: String,
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        timeout_secs: Option<u64>,
    },
    Eval {
        tab_id: String,
        expression: String,
    },
    Close {
        tab_id: String,
    },
    Forward {
        port: u16,
    },
    Forwards {},
    Unforward {
        port: u16,
    },
}

impl BrowserRequest {
    pub fn to_method_and_params(&self) -> (&'static str, Value) {
        let val = serde_json::to_value(self).expect("BrowserRequest serializes");
        let method = match self {
            Self::Tabs { .. } => "browser.tabs",
            Self::Open { .. } => "browser.open",
            Self::Navigate { .. } => "browser.navigate",
            Self::Snapshot { .. } => "browser.snapshot",
            Self::Screenshot { .. } => "browser.screenshot",
            Self::Console { .. } => "browser.console",
            Self::Click { .. } => "browser.click",
            Self::Type { .. } => "browser.type",
            Self::Press { .. } => "browser.press",
            Self::Wait { .. } => "browser.wait",
            Self::RequestUser { .. } => "browser.request_user",
            Self::Eval { .. } => "browser.eval",
            Self::Close { .. } => "browser.close",
            Self::Forward { .. } => "browser.forward",
            Self::Forwards { .. } => "browser.forwards",
            Self::Unforward { .. } => "browser.unforward",
        };
        let params = val.get("params").cloned().unwrap_or(Value::Object(Default::default()));
        (method, params)
    }

    pub fn from_method_and_params(method: &str, params: Value) -> Result<Self, BrowserError> {
        let tag = match method {
            "browser.tabs" => "tabs",
            "browser.open" => "open",
            "browser.navigate" => "navigate",
            "browser.snapshot" => "snapshot",
            "browser.screenshot" => "screenshot",
            "browser.console" => "console",
            "browser.click" => "click",
            "browser.type" => "type",
            "browser.press" => "press",
            "browser.wait" => "wait",
            "browser.request_user" => "request_user",
            "browser.eval" => "eval",
            "browser.close" => "close",
            "browser.forward" => "forward",
            "browser.forwards" => "forwards",
            "browser.unforward" => "unforward",
            other => {
                return Err(BrowserError::new(
                    404,
                    "method_not_found",
                    format!("Unknown browser RPC method: {other}"),
                ));
            }
        };
        serde_json::from_value(serde_json::json!({ "method": tag, "params": params })).map_err(
            |err| BrowserError::bad_request(format!("Invalid parameters for {method}: {err}")),
        )
    }

    /// Suggested client socket read timeout in seconds for this request.
    pub fn client_timeout_secs(&self) -> u64 {
        match self {
            Self::Wait { timeout_ms, .. } => {
                let ms = timeout_ms.unwrap_or(DEFAULT_WAIT_TIMEOUT_MS).min(MAX_WAIT_TIMEOUT_MS);
                (ms / 1000) + 15
            }
            Self::RequestUser { timeout_secs, .. } => {
                let secs = timeout_secs
                    .unwrap_or(DEFAULT_HANDOFF_TIMEOUT_SECS)
                    .min(MAX_HANDOFF_TIMEOUT_SECS);
                secs + 15
            }
            Self::Open { .. } | Self::Navigate { .. } | Self::Forward { .. } => 45,
            _ => 30,
        }
    }
}

// ---- Response DTOs ---------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TabSummary {
    pub tab_id: String,
    pub worktree_path: String,
    pub url: String,
    pub title: String,
    pub loading: bool,
    pub control_state: ControlStateKind,
    pub visible: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TabsResponse {
    pub worktree_path: String,
    pub tabs: Vec<TabSummary>,
}

/// Metadata attached to `OpenResponse` / `NavigateResponse` when a host
/// worktree's loopback address was forwarded from its SSH host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwardedInfo {
    pub host: String,
    pub remote_port: u16,
    pub local_port: u16,
    pub remapped: bool,
    pub reused: bool,
    pub requested_url: String,
    pub note: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenResponse {
    pub tab_id: String,
    pub worktree_path: String,
    pub url: String,
    pub title: String,
    pub control_state: ControlStateKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forwarded: Option<ForwardedInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NavigateResponse {
    pub tab_id: String,
    pub url: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forwarded: Option<ForwardedInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotResponse {
    pub tab_id: String,
    pub url: String,
    pub title: String,
    pub viewport_width: u32,
    pub viewport_height: u32,
    pub ref_count: usize,
    pub truncated: bool,
    pub unread_console_errors: usize,
    pub unread_failed_requests: usize,
    pub tree: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenshotResponse {
    pub tab_id: String,
    pub url: String,
    pub path: String,
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
    /// Base64-encoded PNG bytes (attached as an MCP `image` content block).
    pub data_base64: String,
    #[serde(default)]
    pub page_paused: bool,
    #[serde(default)]
    pub pdf_fallback: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConsoleResponse {
    pub tab_id: String,
    pub url: String,
    pub last_seq: u64,
    pub dropped_rate_limited: u64,
    pub entries: Vec<ConsoleEntry>,
    pub failed_requests: Vec<FailedRequest>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionResponse {
    pub tab_id: String,
    pub url: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitResponse {
    pub tab_id: String,
    pub url: String,
    pub title: String,
    pub matched: String,
    pub elapsed_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffOutcome {
    HandedBack,
    Cancelled,
    Timeout,
    TabClosed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestUserResponse {
    pub outcome: HandoffOutcome,
    pub tab_id: String,
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub allowed_origins_added: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvalResponse {
    pub tab_id: String,
    pub url: String,
    pub value_json: String,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloseResponse {
    pub tab_id: String,
    pub closed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortForwardSummary {
    pub host: String,
    pub worktree_path: String,
    pub remote_port: u16,
    pub local_port: u16,
    pub local_url: String,
    pub remapped: bool,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub tab_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwardResponse {
    pub forward: PortForwardSummary,
    pub reused: bool,
    pub note: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwardsResponse {
    pub worktree_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub forwards: Vec<PortForwardSummary>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnforwardResponse {
    pub host: String,
    pub remote_port: u16,
    pub local_port: u16,
    pub stopped: bool,
}

/// Standard RFC 4648 base64 encoder (no external crate needed).
pub fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 { TABLE[(triple & 0x3f) as usize] as char } else { '=' });
    }
    out
}

/// Standard RFC 4648 base64 decoder.
pub fn base64_decode(raw: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.decode(raw.trim()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_round_trips_through_rpc_envelope() {
        let req = BrowserRequest::Click {
            tab_id: "tab-1".into(),
            element_ref: Some("e4".into()),
            selector: None,
            x: None,
            y: None,
        };
        let caller = BrowserCaller {
            agent_id: Some("agent-1".into()),
            worktree_path: Some("/repo/wt".into()),
            via_mcp: true,
            ..Default::default()
        };
        let env = RpcRequest::new(7, caller.clone(), &req);
        let wire = serde_json::to_string(&env).unwrap();
        let parsed: RpcRequest = serde_json::from_str(&wire).unwrap();
        assert_eq!(parsed.method, "browser.click");
        assert_eq!(parsed.caller, caller);
        let decoded =
            BrowserRequest::from_method_and_params(&parsed.method, parsed.params).unwrap();
        assert_eq!(decoded, req);
    }

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn remote_rpc_hmac_and_escape_safe_chunking() {
        let (grant_id, secret) = generate_remote_browser_token();
        let formatted = format_remote_browser_token(&grant_id, &secret);
        assert_eq!(
            parse_remote_browser_token(&formatted),
            Some((grant_id.as_str(), secret.as_str()))
        );
        assert_eq!(parse_remote_browser_token("not-a-valid-token"), None);

        let req_id = "0123456789abcdef";
        let payload = r#"{"method":"browser.forwards"}"#;
        let mac = compute_remote_rpc_mac(&secret, req_id, payload);
        assert!(verify_remote_rpc_mac(&secret, req_id, payload, &mac));
        // Wrong req_id, wrong payload, or wrong secret must fail.
        assert!(!verify_remote_rpc_mac(&secret, "fedcba9876543210", payload, &mac));
        assert!(!verify_remote_rpc_mac(&secret, req_id, r#"{"method":"browser.open"}"#, &mac));
        let (_, other_secret) = generate_remote_browser_token();
        assert!(!verify_remote_rpc_mac(&other_secret, req_id, payload, &mac));

        // Escape-heavy string (every char escapes to 2 bytes `\"` or 6 bytes `\u0001`).
        let escape_heavy = "\"\\\x01".repeat(400);
        let chunks = chunk_remote_rpc_json(&escape_heavy, 512).unwrap();
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            let encoded = serde_json::to_string(&Value::String(chunk.clone())).unwrap();
            assert!(encoded.len() <= 512, "encoded chunk {} exceeded 512", encoded.len());
        }
        assert_eq!(chunks.concat(), escape_heavy);
    }
}
