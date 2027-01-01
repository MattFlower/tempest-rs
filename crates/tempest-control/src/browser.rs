//! Client for `Tempest.app`'s narrow `browser.sock` JSON-RPC 2.0 socket
//! (approved exception in `PLAN.md` Phase 4).

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tempest_core::browser::protocol::{
    ActionResponse, BROWSER_TOKEN_ENV, BrowserCaller, BrowserError, BrowserRequest, CloseResponse,
    ConsoleResponse, EncryptedRemoteRpcDoc, EncryptedRemoteRpcRequest, EvalResponse,
    ForwardResponse, ForwardsResponse, MAX_RPC_LINE_BYTES, MAX_RPC_RESPONSE_BYTES,
    NavigateResponse, OpenResponse, REMOTE_RPC_MAX_CHUNKS, RemoteRpcDirection, RequestUserResponse,
    RpcRequest, RpcResponse, ScreenshotResponse, SnapshotResponse, TabsResponse, UnforwardResponse,
    WaitResponse, base64_decode, format_remote_rpc_label, open_remote_rpc_doc,
    parse_remote_browser_token, remote_rpc_chunk_doc, remote_rpc_request_doc,
    remote_rpc_response_doc, seal_remote_rpc_doc,
};
use tempest_core::browser::snapshot::{
    UNTRUSTED_CONTENT_NOTICE, quote_untrusted_error, quote_untrusted_text,
    sanitize_untrusted_inline, strip_terminal_escapes,
};
use tempest_core::config::Paths;
use tempest_hc::{HcClient, HcNotice, labels};

use crate::types::{ControlError, ExitCode};

/// How long a host-side browser RPC waits for Tempest on the Mac to acknowledge
/// receipt before concluding Tempest is not running or disconnected.
const REMOTE_RPC_ACK_TIMEOUT: Duration = Duration::from_secs(5);

/// Client talking to `Tempest.app`'s local-only `browser.sock` (`0600`), or
/// relaying through `herdr-core` (`doc` + `tempest.browser-rpc` label) when
/// running inside a terminal on an SSH host.
#[derive(Clone, Debug)]
pub struct BrowserClient {
    pub socket_path: PathBuf,
    pub caller: BrowserCaller,
    pub on_host: bool,
    /// Optional override for the host `herdr-core` socket (used by tests).
    pub hc_socket_override: Option<PathBuf>,
    /// Optional override for `HC_TERMINAL_ID` on a host (used by tests).
    pub hc_terminal_override: Option<String>,
}

impl BrowserClient {
    pub fn new(paths: &Paths, caller: BrowserCaller, on_host: bool) -> Self {
        Self {
            socket_path: paths.browser_socket(),
            caller,
            on_host,
            hc_socket_override: None,
            hc_terminal_override: None,
        }
    }

    pub fn from_env(paths: &Paths, on_host: bool, via_mcp: bool) -> Self {
        let env = |name: &str| {
            std::env::var(name).ok().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
        };
        let worktree_path = env("TEMPEST_WORKSPACE_PATH").or_else(|| env("TEMPEST_WORKTREE_PATH"));
        let cwd = std::env::current_dir()
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty());
        let auth_token = env("TEMPEST_BROWSER_TOKEN")
            .or_else(|| (!via_mcp).then(|| env("TEMPEST_BROWSER_CLI_TOKEN")).flatten());
        let caller = BrowserCaller {
            agent_id: env("TEMPEST_AGENT_ID"),
            terminal_id: env("TEMPEST_TERMINAL_ID"),
            agent_kind: env("TEMPEST_AGENT_KIND"),
            worktree_path,
            cwd,
            auth_token,
            via_mcp,
        };
        Self::new(paths, caller, on_host)
    }

    /// Execute one typed browser request over `browser.sock` (locally) or over
    /// `herdr-core` (when running inside a terminal on an SSH host).
    pub fn call<T: DeserializeOwned>(&self, request: &BrowserRequest) -> Result<T, ControlError> {
        if self.on_host {
            return self.call_over_hc(request);
        }

        #[cfg(unix)]
        {
            use std::os::unix::net::UnixStream;

            verify_trusted_socket_path(&self.socket_path)?;

            let mut stream = UnixStream::connect(&self.socket_path).map_err(|err| {
                let kind = err.kind();
                if matches!(
                    kind,
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) {
                    ControlError::new(
                        503,
                        "app_not_running",
                        "Tempest is not running (browser.sock is unavailable). Open Tempest to drive browser panes.",
                    )
                } else {
                    ControlError::new(
                        503,
                        "browser_socket_error",
                        format!("Could not connect to browser.sock: {err}"),
                    )
                }
            })?;

            // Authenticate the socket server peer UID BEFORE sending any bearer
            // token or RPC payload.
            verify_socket_server_uid(&stream)?;

            let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
            let _ =
                stream.set_read_timeout(Some(Duration::from_secs(request.client_timeout_secs())));

            let envelope = RpcRequest::new(1, self.caller.clone(), request);
            let mut line = serde_json::to_string(&envelope)
                .map_err(|err| ControlError::bad_request(format!("Serialize failed: {err}")))?;
            line.push('\n');
            stream.write_all(line.as_bytes()).and_then(|()| stream.flush()).map_err(|err| {
                ControlError::new(
                    503,
                    "browser_socket_error",
                    format!("Failed to write browser request: {err}"),
                )
            })?;

            let mut reader = BufReader::new(stream).take((MAX_RPC_RESPONSE_BYTES + 1) as u64);
            let mut response_line = String::new();
            let n = reader.read_line(&mut response_line).map_err(|err| {
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) {
                    let mut ce = ControlError::new(
                        408,
                        "timeout",
                        "Timed out waiting for Tempest browser response.",
                    );
                    ce.exit_code = ExitCode::Timeout;
                    ce
                } else {
                    ControlError::new(
                        503,
                        "browser_socket_error",
                        format!("Failed reading browser response: {err}"),
                    )
                }
            })?;
            if n == 0 {
                return Err(ControlError::new(
                    503,
                    "browser_socket_closed",
                    "Tempest closed browser.sock before replying.",
                ));
            }
            if response_line.len() > MAX_RPC_RESPONSE_BYTES {
                return Err(ControlError::new(
                    502,
                    "response_too_large",
                    "Browser response exceeded maximum size limit.",
                ));
            }

            let rpc: RpcResponse = serde_json::from_str(response_line.trim()).map_err(|err| {
                ControlError::new(
                    502,
                    "invalid_response",
                    format!("Malformed response from browser.sock: {err}"),
                )
            })?;
            if let Some(error) = rpc.error {
                return Err(browser_error_to_control(error));
            }
            let result = rpc.result.ok_or_else(|| {
                ControlError::new(
                    502,
                    "invalid_response",
                    "Missing result in browser.sock response.",
                )
            })?;
            serde_json::from_value(result).map_err(|err| {
                ControlError::new(
                    502,
                    "invalid_response",
                    format!("Unexpected browser response shape: {err}"),
                )
            })
        }

        #[cfg(not(unix))]
        {
            let _ = request;
            let mut err = ControlError::new(
                400,
                "unsupported",
                "Browser driving requires Unix domain sockets.",
            );
            err.exit_code = ExitCode::Unsupported;
            Err(err)
        }
    }

    pub fn tabs(&self) -> Result<TabsResponse, ControlError> {
        self.call(&BrowserRequest::Tabs {})
    }

    pub fn open(
        &self,
        url: String,
        focus: bool,
        ephemeral: bool,
    ) -> Result<OpenResponse, ControlError> {
        self.call(&BrowserRequest::Open { url, focus, ephemeral })
    }

    pub fn navigate(
        &self,
        tab_id: String,
        target: tempest_core::browser::protocol::NavigateTarget,
    ) -> Result<NavigateResponse, ControlError> {
        self.call(&BrowserRequest::Navigate { tab_id, target })
    }

    pub fn snapshot(
        &self,
        tab_id: String,
        selector: Option<String>,
        max_depth: Option<u32>,
        interactive_only: bool,
    ) -> Result<SnapshotResponse, ControlError> {
        self.call(&BrowserRequest::Snapshot { tab_id, selector, max_depth, interactive_only })
    }

    pub fn screenshot(
        &self,
        tab_id: String,
        element_ref: Option<String>,
        selector: Option<String>,
        rect: Option<tempest_core::browser::protocol::CaptureRect>,
    ) -> Result<ScreenshotResponse, ControlError> {
        self.call(&BrowserRequest::Screenshot { tab_id, element_ref, selector, rect })
    }

    pub fn console(
        &self,
        tab_id: String,
        level: tempest_core::browser::console::ConsoleFilter,
        since: Option<u64>,
        clear: bool,
    ) -> Result<ConsoleResponse, ControlError> {
        self.call(&BrowserRequest::Console { tab_id, level, since, clear })
    }

    pub fn click(
        &self,
        tab_id: String,
        element_ref: Option<String>,
        selector: Option<String>,
        x: Option<f64>,
        y: Option<f64>,
    ) -> Result<ActionResponse, ControlError> {
        self.call(&BrowserRequest::Click { tab_id, element_ref, selector, x, y })
    }

    pub fn type_text(
        &self,
        tab_id: String,
        element_ref: Option<String>,
        selector: Option<String>,
        text: String,
        clear: bool,
        submit: bool,
    ) -> Result<ActionResponse, ControlError> {
        self.call(&BrowserRequest::Type { tab_id, element_ref, selector, text, clear, submit })
    }

    pub fn press(
        &self,
        tab_id: String,
        key: String,
        element_ref: Option<String>,
    ) -> Result<ActionResponse, ControlError> {
        self.call(&BrowserRequest::Press { tab_id, key, element_ref })
    }

    pub fn wait(
        &self,
        tab_id: String,
        selector: Option<String>,
        text: Option<String>,
        load: bool,
        network_idle: bool,
        timeout_ms: Option<u64>,
    ) -> Result<WaitResponse, ControlError> {
        self.call(&BrowserRequest::Wait { tab_id, selector, text, load, network_idle, timeout_ms })
    }

    pub fn request_user(
        &self,
        tab_id: String,
        reason: String,
        url: Option<String>,
        timeout_secs: Option<u64>,
    ) -> Result<RequestUserResponse, ControlError> {
        self.call(&BrowserRequest::RequestUser { tab_id, reason, url, timeout_secs })
    }

    pub fn eval(&self, tab_id: String, expression: String) -> Result<EvalResponse, ControlError> {
        self.call(&BrowserRequest::Eval { tab_id, expression })
    }

    pub fn close(&self, tab_id: String) -> Result<CloseResponse, ControlError> {
        self.call(&BrowserRequest::Close { tab_id })
    }

    pub fn forward(&self, port: u16) -> Result<ForwardResponse, ControlError> {
        self.call(&BrowserRequest::Forward { port })
    }

    pub fn forwards(&self) -> Result<ForwardsResponse, ControlError> {
        self.call(&BrowserRequest::Forwards {})
    }

    pub fn unforward(&self, port: u16) -> Result<UnforwardResponse, ControlError> {
        self.call(&BrowserRequest::Unforward { port })
    }

    /// Relay a browser RPC from an SSH host terminal to `Tempest.app` on the
    /// Mac over the existing `herdr-core` connection (no extra socket or tunnel
    /// needed): writes the request into a short-lived doc, notifies Tempest via
    /// the terminal's `tempest.browser-rpc` label (carrying transport-verified
    /// terminal/machine identity), and awaits the response doc event.
    fn call_over_hc<T: DeserializeOwned>(
        &self,
        request: &BrowserRequest,
    ) -> Result<T, ControlError> {
        let socket = self
            .hc_socket_override
            .clone()
            .or_else(|| std::env::var_os("HC_TERMINAL_SOCKET").filter(|v| !v.is_empty()).map(PathBuf::from))
            .ok_or_else(|| {
                ControlError::new(
                    503,
                    "app_not_running",
                    "Browser tools on an SSH host require a Tempest herdr-core terminal (HC_TERMINAL_SOCKET is not set).",
                )
            })?;
        let hc_terminal = self
            .hc_terminal_override
            .clone()
            .or_else(|| {
                std::env::var("HC_TERMINAL_ID").ok().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
            })
            .ok_or_else(|| {
                ControlError::new(
                    503,
                    "app_not_running",
                    "Browser tools on an SSH host require a Tempest herdr-core terminal (HC_TERMINAL_ID is not set).",
                )
            })?;

        let raw_token = self
            .caller
            .auth_token
            .as_deref()
            .map(str::to_owned)
            .or_else(|| std::env::var(BROWSER_TOKEN_ENV).ok().filter(|s| !s.trim().is_empty()))
            .ok_or_else(|| {
                ControlError::new(
                    401,
                    "unauthorized",
                    "Browser tools on an SSH host require a Tempest-issued session capability (TEMPEST_BROWSER_TOKEN). Start a new agent or shell tab in this host worktree.",
                )
            })?;
        let (grant_id, secret_hex) = parse_remote_browser_token(&raw_token).ok_or_else(|| {
            ControlError::new(
                401,
                "unauthorized",
                "Invalid TEMPEST_BROWSER_TOKEN for SSH host browser control. Start a new agent or shell tab in this host worktree.",
            )
        })?;

        let client = HcClient::connect_socket(&socket).map_err(|err| {
            ControlError::new(
                503,
                "app_not_running",
                format!("Could not connect to herdr-core on this host: {err}"),
            )
        })?;

        let req_id: String = uuid::Uuid::new_v4().simple().to_string().chars().take(16).collect();
        let req_doc = remote_rpc_request_doc(&req_id);
        let resp_doc = remote_rpc_response_doc(&req_id);

        // Strip raw `auth_token` before writing into the host `herdr-core` doc so
        // no sibling client on the same host core can ever sniff the secret;
        // authenticate this request with a single-use HMAC-SHA256 bound to
        // `(req_id, canonical_payload)`.
        let mut caller_for_wire = self.caller.clone();
        caller_for_wire.auth_token = None;
        let envelope = RpcRequest::new(1, caller_for_wire, request);
        let payload = serde_json::to_string(&envelope)
            .map_err(|err| ControlError::bad_request(format!("Serialize failed: {err}")))?;
        if payload.len() > MAX_RPC_LINE_BYTES {
            return Err(ControlError::bad_request("Browser RPC request exceeded size limit."));
        }
        let ct = seal_remote_rpc_doc(
            secret_hex,
            grant_id,
            &req_id,
            RemoteRpcDirection::Request,
            0,
            payload.as_bytes(),
        )
        .ok_or_else(|| {
            ControlError::new(500, "internal_error", "Failed encrypting browser RPC.")
        })?;
        let encrypted_req = EncryptedRemoteRpcRequest { grant_id: grant_id.to_owned(), ct };
        let req_value = serde_json::to_value(&encrypted_req)
            .map_err(|err| ControlError::bad_request(format!("Serialize failed: {err}")))?;

        let (tx, rx) = mpsc::channel();
        client
            .subscribe_docs(&[&resp_doc], move |notice| {
                let _ = tx.send(notice);
            })
            .map_err(|err| {
                ControlError::new(
                    503,
                    "browser_socket_error",
                    format!("Failed subscribing for browser reply on host: {err}"),
                )
            })?;

        let req_ver = client.doc_set(None, &req_doc, req_value, 0).map_err(|err| {
            ControlError::new(
                503,
                "browser_socket_error",
                format!("Failed staging browser request on host: {err}"),
            )
        })?;

        let counter =
            SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(1);
        let label_value = format_remote_rpc_label(counter, &req_id).ok_or_else(|| {
            ControlError::new(500, "internal_error", "Generated invalid remote RPC id.")
        })?;
        let mut label_map = BTreeMap::new();
        label_map.insert(labels::BROWSER_RPC.to_owned(), label_value);
        if let Err(err) = client.label(&hc_terminal, &label_map) {
            let _ = client.doc_set(None, &req_doc, Value::Null, req_ver);
            return Err(ControlError::new(
                503,
                "browser_socket_error",
                format!("Failed signaling Tempest over herdr-core: {err}"),
            ));
        }

        let started = Instant::now();
        let ack_deadline = started + REMOTE_RPC_ACK_TIMEOUT;
        let full_deadline = started + Duration::from_secs(request.client_timeout_secs());
        let mut acked = false;
        let mut last_version = 0u64;

        let cleanup_docs = |c: &HcClient| {
            if let Ok((val, ver)) = c.doc_get(None, &req_doc)
                && !val.is_null()
            {
                let _ = c.doc_set(None, &req_doc, Value::Null, ver);
            }
            if let Ok((val, ver)) = c.doc_get(None, &resp_doc)
                && !val.is_null()
            {
                if let Ok(doc) = serde_json::from_value::<EncryptedRemoteRpcDoc>(val)
                    && let Some(plain) = open_remote_rpc_doc(
                        secret_hex,
                        grant_id,
                        &req_id,
                        RemoteRpcDirection::Manifest,
                        0,
                        &doc.ct,
                    )
                    && let Ok(manifest) = serde_json::from_slice::<Value>(&plain)
                    && let Some(chunk_count) = manifest.get("chunks").and_then(Value::as_u64)
                {
                    let count = (chunk_count as usize).min(REMOTE_RPC_MAX_CHUNKS);
                    for i in 0..count {
                        let cname = remote_rpc_chunk_doc(&req_id, i);
                        if let Ok((cval, cver)) = c.doc_get(None, &cname)
                            && !cval.is_null()
                        {
                            let _ = c.doc_set(None, &cname, Value::Null, cver);
                        }
                    }
                }
                let _ = c.doc_set(None, &resp_doc, Value::Null, ver);
            }
        };

        let check_response = |c: &HcClient,
                              acked: &mut bool,
                              last_version: &mut u64|
         -> Result<Option<RpcResponse>, ControlError> {
            let (val, ver) = c.doc_get(None, &resp_doc).map_err(|err| {
                ControlError::new(
                    503,
                    "browser_socket_error",
                    format!("Failed reading browser reply doc: {err}"),
                )
            })?;
            if ver <= *last_version || val.is_null() {
                return Ok(None);
            }
            *last_version = ver;
            let enc: EncryptedRemoteRpcDoc = serde_json::from_value(val).map_err(|_| {
                ControlError::new(
                    502,
                    "invalid_response",
                    "Rejected unauthenticated or malformed remote browser reply.",
                )
            })?;

            // 1. Check authenticated ACK.
            if let Some(plain) = open_remote_rpc_doc(
                secret_hex,
                grant_id,
                &req_id,
                RemoteRpcDirection::Ack,
                0,
                &enc.ct,
            ) {
                if serde_json::from_slice::<Value>(&plain)
                    .ok()
                    .and_then(|v| v.get("status").and_then(Value::as_str).map(str::to_owned))
                    .as_deref()
                    == Some("ack")
                {
                    *acked = true;
                    return Ok(None);
                }
                return Err(ControlError::new(
                    502,
                    "invalid_response",
                    "Malformed authenticated ACK from Tempest.",
                ));
            }

            let _ = c.doc_set(None, &resp_doc, Value::Null, ver);

            // 2. Check authenticated single-document response.
            if let Some(plain) = open_remote_rpc_doc(
                secret_hex,
                grant_id,
                &req_id,
                RemoteRpcDirection::Response,
                0,
                &enc.ct,
            ) {
                if plain.len() > MAX_RPC_RESPONSE_BYTES {
                    return Err(ControlError::new(
                        502,
                        "response_too_large",
                        "Browser response exceeded maximum size limit.",
                    ));
                }
                let rpc: RpcResponse = serde_json::from_slice(&plain).map_err(|err| {
                    ControlError::new(
                        502,
                        "invalid_response",
                        format!("Malformed remote browser response: {err}"),
                    )
                })?;
                return Ok(Some(rpc));
            }

            // 3. Check authenticated chunked manifest.
            let Some(manifest_plain) = open_remote_rpc_doc(
                secret_hex,
                grant_id,
                &req_id,
                RemoteRpcDirection::Manifest,
                0,
                &enc.ct,
            ) else {
                return Err(ControlError::new(
                    502,
                    "invalid_response",
                    "Remote browser reply failed AEAD authentication.",
                ));
            };
            let manifest: Value = serde_json::from_slice(&manifest_plain).map_err(|err| {
                ControlError::new(
                    502,
                    "invalid_response",
                    format!("Malformed remote browser manifest: {err}"),
                )
            })?;
            let Some(chunk_count) = manifest.get("chunks").and_then(Value::as_u64) else {
                return Err(ControlError::new(
                    502,
                    "invalid_response",
                    "Remote browser manifest missing chunk count.",
                ));
            };
            let count = chunk_count as usize;
            if count == 0 || count > REMOTE_RPC_MAX_CHUNKS {
                return Err(ControlError::new(
                    502,
                    "invalid_response",
                    "Remote browser response had an invalid chunk count.",
                ));
            }
            let mut joined = Vec::new();
            for i in 0..count {
                let cname = remote_rpc_chunk_doc(&req_id, i);
                let (cval, cver) = c.doc_get(None, &cname).map_err(|err| {
                    ControlError::new(
                        502,
                        "invalid_response",
                        format!("Missing remote browser response chunk {i}: {err}"),
                    )
                })?;
                let _ = c.doc_set(None, &cname, Value::Null, cver);
                let cdoc: EncryptedRemoteRpcDoc = serde_json::from_value(cval).map_err(|_| {
                    ControlError::new(
                        502,
                        "invalid_response",
                        format!("Malformed remote browser response chunk {i}."),
                    )
                })?;
                let Some(part) = open_remote_rpc_doc(
                    secret_hex,
                    grant_id,
                    &req_id,
                    RemoteRpcDirection::Chunk,
                    i,
                    &cdoc.ct,
                ) else {
                    return Err(ControlError::new(
                        502,
                        "invalid_response",
                        format!("Remote browser response chunk {i} failed AEAD authentication."),
                    ));
                };
                if joined.len() + part.len() > MAX_RPC_RESPONSE_BYTES {
                    return Err(ControlError::new(
                        502,
                        "response_too_large",
                        "Browser response exceeded maximum size limit.",
                    ));
                }
                joined.extend_from_slice(&part);
            }
            let rpc: RpcResponse = serde_json::from_slice(&joined).map_err(|err| {
                ControlError::new(
                    502,
                    "invalid_response",
                    format!("Malformed chunked remote browser response: {err}"),
                )
            })?;
            Ok(Some(rpc))
        };

        // Check immediately in case Tempest answered before we entered the wait loop.
        if let Some(rpc) = check_response(&client, &mut acked, &mut last_version)? {
            return decode_rpc_response(rpc);
        }

        loop {
            let now = Instant::now();
            let deadline = if acked { full_deadline } else { ack_deadline.min(full_deadline) };
            let Some(remaining) = deadline.checked_duration_since(now) else {
                cleanup_docs(&client);
                if !acked {
                    return Err(ControlError::new(
                        503,
                        "app_not_running",
                        "Tempest on your Mac did not answer the browser request. Make sure Tempest is running and connected to this host.",
                    ));
                }
                let mut ce = ControlError::new(
                    408,
                    "timeout",
                    "Timed out waiting for Tempest browser response.",
                );
                ce.exit_code = ExitCode::Timeout;
                return Err(ce);
            };
            match rx.recv_timeout(remaining.min(Duration::from_millis(250))) {
                Ok(HcNotice::Event(ev)) if ev.kind == "doc" => {
                    if ev.data.get("name").and_then(Value::as_str) == Some(resp_doc.as_str())
                        && let Some(rpc) = check_response(&client, &mut acked, &mut last_version)?
                    {
                        return decode_rpc_response(rpc);
                    }
                }
                Ok(HcNotice::Resync) | Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Some(rpc) = check_response(&client, &mut acked, &mut last_version)? {
                        return decode_rpc_response(rpc);
                    }
                }
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    cleanup_docs(&client);
                    return Err(ControlError::new(
                        503,
                        "browser_socket_closed",
                        "herdr-core connection closed before Tempest replied.",
                    ));
                }
            }
        }
    }
}

fn decode_rpc_response<T: DeserializeOwned>(rpc: RpcResponse) -> Result<T, ControlError> {
    if let Some(error) = rpc.error {
        return Err(browser_error_to_control(error));
    }
    let result = rpc.result.ok_or_else(|| {
        ControlError::new(502, "invalid_response", "Missing result in browser response.")
    })?;
    serde_json::from_value(result).map_err(|err| {
        ControlError::new(
            502,
            "invalid_response",
            format!("Unexpected browser response shape: {err}"),
        )
    })
}

#[cfg(unix)]
fn verify_trusted_socket_path(socket_path: &std::path::Path) -> Result<(), ControlError> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    // SAFETY: `geteuid()` has no invariants.
    let uid = unsafe { libc::geteuid() };
    if let Some(parent) = socket_path.parent() {
        let pmeta = match std::fs::symlink_metadata(parent) {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(ControlError::new(
                    503,
                    "app_not_running",
                    "Tempest is not running (browser.sock is unavailable). Open Tempest to drive browser panes.",
                ));
            }
            Err(err) => {
                return Err(ControlError::new(
                    503,
                    "browser_socket_error",
                    format!("Could not inspect browser.sock parent: {err}"),
                ));
            }
        };
        if pmeta.file_type().is_symlink() || !pmeta.file_type().is_dir() {
            return Err(ControlError::new(
                403,
                "untrusted_browser_socket",
                "Refusing to connect: browser.sock parent is not a real directory.",
            ));
        }
        if pmeta.uid() != uid {
            return Err(ControlError::new(
                403,
                "untrusted_browser_socket",
                "Refusing to connect: browser.sock parent is not owned by the current user.",
            ));
        }
        if pmeta.mode() & 0o022 != 0 {
            return Err(ControlError::new(
                403,
                "untrusted_browser_socket",
                "Refusing to connect: browser.sock parent directory is group- or world-writable.",
            ));
        }
    }
    let smeta = match std::fs::symlink_metadata(socket_path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(ControlError::new(
                503,
                "app_not_running",
                "Tempest is not running (browser.sock is unavailable). Open Tempest to drive browser panes.",
            ));
        }
        Err(err) => {
            return Err(ControlError::new(
                503,
                "browser_socket_error",
                format!("Could not inspect browser.sock: {err}"),
            ));
        }
    };
    if smeta.file_type().is_symlink() || !smeta.file_type().is_socket() {
        return Err(ControlError::new(
            403,
            "untrusted_browser_socket",
            "Refusing to connect: browser.sock path is not a Unix domain socket.",
        ));
    }
    if smeta.uid() != uid {
        return Err(ControlError::new(
            403,
            "untrusted_browser_socket",
            "Refusing to connect: browser.sock is not owned by the current user.",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn verify_socket_server_uid(stream: &std::os::unix::net::UnixStream) -> Result<(), ControlError> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        let mut euid: libc::uid_t = 0;
        let mut egid: libc::gid_t = 0;
        // SAFETY: `getpeereid` writes into valid stack variables for a live Unix socket fd.
        let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) };
        if rc != 0 {
            return Err(ControlError::new(
                403,
                "untrusted_browser_socket",
                "Could not verify browser.sock server peer UID.",
            ));
        }
        // SAFETY: `geteuid()` has no invariants.
        let my_uid = unsafe { libc::geteuid() };
        if euid != my_uid {
            return Err(ControlError::new(
                403,
                "untrusted_browser_socket",
                "Refusing to send credentials: browser.sock peer UID does not match current user.",
            ));
        }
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
        if rc != 0 {
            return Err(ControlError::new(
                403,
                "untrusted_browser_socket",
                "Could not verify browser.sock server peer UID.",
            ));
        }
        // SAFETY: `geteuid()` has no invariants.
        let my_uid = unsafe { libc::geteuid() };
        if cred.uid != my_uid {
            return Err(ControlError::new(
                403,
                "untrusted_browser_socket",
                "Refusing to send credentials: browser.sock peer UID does not match current user.",
            ));
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = stream;
    }
    Ok(())
}

/// Copy a server-captured screenshot PNG to a CLI-requested destination path
/// without ever writing arbitrary paths from the GUI app process.
///
/// Uses `create_new(true)` (`O_CREAT | O_EXCL`) so it never follows an existing
/// symlink and never silently overwrites an existing file.
pub fn export_screenshot_to_path(src_path: &str, dest_path: &str) -> Result<String, ControlError> {
    let dest = std::path::Path::new(dest_path);
    if dest_path.trim().is_empty() {
        return Err(ControlError::bad_request("--save path cannot be empty."));
    }
    if let Ok(meta) = std::fs::symlink_metadata(dest) {
        if meta.file_type().is_symlink() {
            return Err(ControlError::bad_request(format!(
                "Refusing to write screenshot through symlink '{}'.",
                dest.display()
            )));
        }
        return Err(ControlError::bad_request(format!(
            "Destination '{}' already exists; choose a new path for --save.",
            dest.display()
        )));
    }
    let bytes = std::fs::read(src_path).map_err(|err| {
        ControlError::new(
            500,
            "screenshot_read_failed",
            format!("Failed reading captured screenshot: {err}"),
        )
    })?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(dest).map_err(|err| {
        ControlError::new(
            400,
            "screenshot_export_failed",
            format!("Could not create '{}': {err}", dest.display()),
        )
    })?;
    file.write_all(&bytes).and_then(|()| file.flush()).map_err(|err| {
        ControlError::new(
            500,
            "screenshot_export_failed",
            format!("Failed writing '{}': {err}", dest.display()),
        )
    })?;
    Ok(dest.to_string_lossy().into_owned())
}

/// Write a base64-encoded screenshot PNG directly to `dest_path` (used on SSH
/// hosts where `ScreenshotResponse::path` refers to a file on the Mac).
pub fn export_screenshot_base64_to_path(
    base64_data: &str,
    dest_path: &str,
) -> Result<String, ControlError> {
    let dest = std::path::Path::new(dest_path);
    if dest_path.trim().is_empty() {
        return Err(ControlError::bad_request("--save path cannot be empty."));
    }
    if let Ok(meta) = std::fs::symlink_metadata(dest) {
        if meta.file_type().is_symlink() {
            return Err(ControlError::bad_request(format!(
                "Refusing to write screenshot through symlink '{}'.",
                dest.display()
            )));
        }
        return Err(ControlError::bad_request(format!(
            "Destination '{}' already exists; choose a new path for --save.",
            dest.display()
        )));
    }
    let bytes = base64_decode(base64_data).ok_or_else(|| {
        ControlError::new(502, "invalid_response", "Screenshot payload was not valid base64.")
    })?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(dest).map_err(|err| {
        ControlError::new(
            400,
            "screenshot_export_failed",
            format!("Could not create '{}': {err}", dest.display()),
        )
    })?;
    file.write_all(&bytes).and_then(|()| file.flush()).map_err(|err| {
        ControlError::new(
            500,
            "screenshot_export_failed",
            format!("Failed writing '{}': {err}", dest.display()),
        )
    })?;
    Ok(dest.to_string_lossy().into_owned())
}

fn browser_error_to_control(error: BrowserError) -> ControlError {
    let exit_code = match error.code.as_str() {
        "timeout" => ExitCode::Timeout,
        "unsupported_on_host" => ExitCode::Unsupported,
        _ => ExitCode::Error,
    };
    let safe_message = match error.code.as_str() {
        "eval_error" | "js_error" | "navigation_failed"
            if !error.message.contains("<<<UNTRUSTED_PAGE_ERROR:") =>
        {
            quote_untrusted_error(&error.code, &error.message)
        }
        _ => strip_terminal_escapes(&error.message),
    };
    let mut err = ControlError::new(error.status, &error.code, safe_message);
    err.exit_code = exit_code;
    err
}

// ---- Untrusted page content formatting (shared by MCP & CLI) ---------------

/// Format a `browser_snapshot` response with explicit untrusted-content delimiters.
pub fn format_snapshot_quoted(resp: &SnapshotResponse) -> String {
    let title = sanitize_untrusted_inline(&resp.title, 256);
    let url = sanitize_untrusted_inline(&resp.url, 1024);
    let mut out = format!(
        "Tab: {}\nURL: {url}\nViewport: {}x{}\nRefs: {}{}\nUnread console errors: {}\nUnread failed requests: {}\nNote: {UNTRUSTED_CONTENT_NOTICE}\n",
        resp.tab_id,
        resp.viewport_width,
        resp.viewport_height,
        resp.ref_count,
        if resp.truncated { " (truncated)" } else { "" },
        resp.unread_console_errors,
        resp.unread_failed_requests,
    );
    out.push_str(&quote_untrusted_text("page_title", &title));
    out.push('\n');
    out.push_str(&quote_untrusted_text("dom_snapshot", &resp.tree));
    out
}

/// Format a `browser_console` response with explicit untrusted-content delimiters.
pub fn format_console_quoted(resp: &ConsoleResponse) -> String {
    let url = sanitize_untrusted_inline(&resp.url, 1024);
    let mut out = format!("Tab: {}\nURL: {url}\nLast seq: {}\n", resp.tab_id, resp.last_seq);
    if resp.dropped_rate_limited > 0 {
        out.push_str(&format!("Dropped (rate-limited): {}\n", resp.dropped_rate_limited));
    }
    out.push_str(&format!("Note: {UNTRUSTED_CONTENT_NOTICE}\n"));

    let console_lines: Vec<String> = resp
        .entries
        .iter()
        .map(|entry| {
            let loc = match (&entry.source, entry.line) {
                (Some(src), Some(line)) => format!(" ({src}:{line})"),
                (Some(src), None) => format!(" ({src})"),
                _ => String::new(),
            };
            format!("[#{} {}]{loc} {}", entry.seq, entry.level.as_str(), entry.text)
        })
        .collect();
    out.push_str(&quote_untrusted_text("console", &console_lines.join("\n")));
    out.push('\n');

    let req_lines: Vec<String> = resp
        .failed_requests
        .iter()
        .map(|req| {
            let status = req
                .status
                .map(|s| format!("HTTP {s}"))
                .or_else(|| req.error.clone())
                .unwrap_or_else(|| "failed".into());
            let dur = req.duration_ms.map(|ms| format!(" ({ms}ms)")).unwrap_or_default();
            format!("[#{}] {} {} -> {status}{dur}", req.seq, req.method, req.url)
        })
        .collect();
    out.push_str(&quote_untrusted_text("failed_requests", &req_lines.join("\n")));
    out
}

/// Format a `browser_eval` response with explicit untrusted-content delimiters.
pub fn format_eval_quoted(resp: &EvalResponse) -> String {
    let url = sanitize_untrusted_inline(&resp.url, 1024);
    let trunc = if resp.truncated { " (truncated)" } else { "" };
    format!(
        "Tab: {}\nURL: {url}{trunc}\nNote: {UNTRUSTED_CONTENT_NOTICE}\n{}",
        resp.tab_id,
        quote_untrusted_text("eval_result", &resp.value_json)
    )
}

/// Build JSON metadata for `browser_snapshot` with quoted untrusted fields.
pub fn snapshot_to_safe_json(resp: &SnapshotResponse) -> Value {
    json!({
        "tabId": resp.tab_id,
        "url": sanitize_untrusted_inline(&resp.url, 1024),
        "title": quote_untrusted_text("page_title", &sanitize_untrusted_inline(&resp.title, 256)),
        "viewportWidth": resp.viewport_width,
        "viewportHeight": resp.viewport_height,
        "refCount": resp.ref_count,
        "truncated": resp.truncated,
        "unreadConsoleErrors": resp.unread_console_errors,
        "unreadFailedRequests": resp.unread_failed_requests,
        "untrustedPageContent": true,
        "untrustedContentNotice": UNTRUSTED_CONTENT_NOTICE,
        "tree": quote_untrusted_text("dom_snapshot", &resp.tree),
    })
}

/// Build JSON metadata for `browser_console` with quoted untrusted fields.
pub fn console_to_safe_json(resp: &ConsoleResponse) -> Value {
    let entries: Vec<Value> = resp
        .entries
        .iter()
        .map(|e| {
            json!({
                "seq": e.seq,
                "timestampMs": e.timestamp_ms,
                "level": e.level,
                "text": quote_untrusted_text("console_entry", &e.text),
                "source": e.source.as_deref().map(|s| sanitize_untrusted_inline(s, 512)),
                "line": e.line,
                "column": e.column,
            })
        })
        .collect();
    let failed: Vec<Value> = resp
        .failed_requests
        .iter()
        .map(|r| {
            json!({
                "seq": r.seq,
                "timestampMs": r.timestamp_ms,
                "method": r.method,
                "url": sanitize_untrusted_inline(&r.url, 1024),
                "status": r.status,
                "error": r.error.as_deref().map(|e| quote_untrusted_text("network_error", e)),
                "durationMs": r.duration_ms,
            })
        })
        .collect();
    json!({
        "tabId": resp.tab_id,
        "url": sanitize_untrusted_inline(&resp.url, 1024),
        "lastSeq": resp.last_seq,
        "droppedRateLimited": resp.dropped_rate_limited,
        "untrustedPageContent": true,
        "untrustedContentNotice": UNTRUSTED_CONTENT_NOTICE,
        "entries": entries,
        "failedRequests": failed,
    })
}

/// Build JSON metadata for `browser_eval` with quoted untrusted value.
pub fn eval_to_safe_json(resp: &EvalResponse) -> Value {
    json!({
        "tabId": resp.tab_id,
        "url": sanitize_untrusted_inline(&resp.url, 1024),
        "truncated": resp.truncated,
        "untrustedPageContent": true,
        "untrustedContentNotice": UNTRUSTED_CONTENT_NOTICE,
        "valueJson": quote_untrusted_text("eval_result", &resp.value_json),
    })
}

/// Build JSON metadata for `browser_screenshot` (omitting raw base64 in metadata
/// text when MCP attaches it as a separate `image` content block).
pub fn screenshot_metadata_json(resp: &ScreenshotResponse, include_base64: bool) -> Value {
    let mut obj = json!({
        "tabId": resp.tab_id,
        "url": sanitize_untrusted_inline(&resp.url, 1024),
        "path": resp.path,
        "mimeType": resp.mime_type,
        "width": resp.width,
        "height": resp.height,
        "pagePaused": resp.page_paused,
        "pdfFallback": resp.pdf_fallback,
    });
    if include_base64 {
        obj["dataBase64"] = Value::String(resp.data_base64.clone());
    }
    obj
}

/// Sanitize page titles inside `TabsResponse` / `OpenResponse` / `NavigateResponse`
/// / `ActionResponse` / `WaitResponse` / `RequestUserResponse` before returning to agents.
pub fn quote_page_title(title: &str) -> String {
    quote_untrusted_text("page_title", &sanitize_untrusted_inline(title, 256))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use tempest_core::browser::control::ControlStateKind;

    #[test]
    fn client_returns_app_not_running_when_socket_missing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let client = BrowserClient::new(&paths, BrowserCaller::default(), false);
        let err = client.tabs().unwrap_err();
        assert_eq!(err.code, "app_not_running");
        assert_eq!(err.status, 503);
    }

    #[test]
    fn client_reports_missing_hc_context_on_ssh_host() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let mut client = BrowserClient::new(&paths, BrowserCaller::default(), true);
        client.hc_socket_override = Some(dir.path().join("missing.sock"));
        client.hc_terminal_override = Some("t1".into());
        // Without a Mac-issued TEMPEST_BROWSER_TOKEN, host RPC fails closed as unauthorized.
        let unauth = client.tabs().unwrap_err();
        assert_eq!(unauth.code, "unauthorized");
        assert_eq!(unauth.status, 401);

        // With a valid capability token format and an unreachable host socket, reports app_not_running.
        let (gid, sec) = tempest_core::browser::protocol::generate_remote_browser_token();
        client.caller.auth_token =
            Some(tempest_core::browser::protocol::format_remote_browser_token(&gid, &sec));
        let err = client.tabs().unwrap_err();
        assert_eq!(err.code, "app_not_running");
        assert_eq!(err.status, 503);
    }

    #[test]
    fn client_round_trips_against_mock_unix_socket() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let sock = paths.browser_socket();
        if let Some(parent) = sock.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let listener = UnixListener::bind(&sock).unwrap();

        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let req: RpcRequest = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(req.method, "browser.open");
            let resp = RpcResponse::ok(
                req.id,
                serde_json::to_value(OpenResponse {
                    tab_id: "tab-42".into(),
                    worktree_path: "/repo/wt".into(),
                    url: "http://localhost:3000/".into(),
                    title: "Demo App".into(),
                    control_state: ControlStateKind::AgentDriving,
                    forwarded: None,
                })
                .unwrap(),
            );
            let mut out = serde_json::to_string(&resp).unwrap();
            out.push('\n');
            stream.write_all(out.as_bytes()).unwrap();
        });

        let client = BrowserClient::new(&paths, BrowserCaller::default(), false);
        let opened = client.open("http://localhost:3000/".into(), false, false).unwrap();
        assert_eq!(opened.tab_id, "tab-42");
        assert_eq!(opened.control_state, ControlStateKind::AgentDriving);
        handle.join().unwrap();
    }

    #[test]
    fn export_screenshot_refuses_symlinks_and_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("capture.png");
        std::fs::write(&src, b"\x89PNG\r\n\x1a\n").unwrap();

        let existing = dir.path().join("existing.png");
        std::fs::write(&existing, b"keep-me").unwrap();
        let err = export_screenshot_to_path(src.to_str().unwrap(), existing.to_str().unwrap())
            .unwrap_err();
        assert!(err.message.contains("already exists"));
        assert_eq!(std::fs::read(&existing).unwrap(), b"keep-me");

        let link = dir.path().join("link.png");
        std::os::unix::fs::symlink(&existing, &link).unwrap();
        let err =
            export_screenshot_to_path(src.to_str().unwrap(), link.to_str().unwrap()).unwrap_err();
        assert!(err.message.contains("symlink"));
        assert_eq!(std::fs::read(&existing).unwrap(), b"keep-me");

        let fresh = dir.path().join("exported.png");
        let saved =
            export_screenshot_to_path(src.to_str().unwrap(), fresh.to_str().unwrap()).unwrap();
        assert_eq!(saved, fresh.to_string_lossy());
        assert_eq!(std::fs::read(&fresh).unwrap(), b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn client_refuses_writable_parent_or_symlink_without_sending_token() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let sock_dir = dir.path().join("writable");
        std::fs::create_dir(&sock_dir).unwrap();
        std::fs::set_permissions(&sock_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let sock = sock_dir.join("browser.sock");
        let _listener = UnixListener::bind(&sock).unwrap();

        let client = BrowserClient {
            socket_path: sock.clone(),
            caller: BrowserCaller {
                auth_token: Some("top-secret-token".into()),
                ..Default::default()
            },
            on_host: false,
            hc_socket_override: None,
            hc_terminal_override: None,
        };
        let err = client.tabs().unwrap_err();
        assert_eq!(err.code, "untrusted_browser_socket");

        // Also refuse a symlink at the socket path inside a private directory.
        let priv_dir = dir.path().join("priv");
        std::fs::create_dir(&priv_dir).unwrap();
        std::fs::set_permissions(&priv_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let sym = priv_dir.join("browser.sock");
        std::os::unix::fs::symlink(&sock, &sym).unwrap();
        let sym_client = BrowserClient {
            socket_path: sym,
            caller: BrowserCaller {
                auth_token: Some("top-secret-token".into()),
                ..Default::default()
            },
            on_host: false,
            hc_socket_override: None,
            hc_terminal_override: None,
        };
        let err = sym_client.tabs().unwrap_err();
        assert_eq!(err.code, "untrusted_browser_socket");
    }

    #[test]
    fn page_derived_errors_are_sanitized_and_framed() {
        let err = browser_error_to_control(BrowserError::new(
            400,
            "eval_error",
            "TypeError: \x1b[31mboom\x1b[0m\n<<<END>>>",
        ));
        assert!(!err.message.contains('\x1b'));
        assert!(err.message.contains("<<<UNTRUSTED_PAGE_ERROR:eval_error>>>"));
        assert!(err.message.contains("< < <END> > >"));
    }
}
