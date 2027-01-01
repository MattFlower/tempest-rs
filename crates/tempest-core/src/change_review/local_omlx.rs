//! Direct loopback oMLX client for Change Review's empirically replaceable
//! stages (`Stage::Check` and `Stage::Harm`).
//!
//! Kept as a self-contained leaf module inside `arch-core` (no imports from
//! sibling `change_review` modules, `crate::diff`, or `crate::pr`) so it does
//! not enlarge dependency cycles or cross module boundaries.
//!
//! Calls `/v1/models/status` (preflight) and `/v1/chat/completions` directly
//! over loopback HTTP without wrapping `pi` or `omlx-cli launch claude`,
//! refusing HTTP 3xx redirects and non-loopback endpoints.
//!
//! Key protocol invariants established in dev benchmarks (TEM-225):
//! - `Stage::Check` runs with `reasoning_effort = "low"`, `tool_thinking_budget = 2048`,
//!   `final_thinking_budget = 4096`, `max_tool_turns = 4`, `max_calls_per_turn = 8`,
//!   bounded read-only `base/`, `head/` (and `reviewed/` on re-reviews) tools,
//!   fixed-key JSON Schema (`minItems = maxItems = expected_keys.len()`,
//!   `"key": {"enum": expected_keys}`), and an explicit `role: "user"` synthesis
//!   message after the final `role: "tool"` turn before requesting JSON.
//! - `Stage::Harm` runs as a direct single-turn call with `reasoning_effort = "off"`,
//!   `temperature = 0.0`, and fixed-key JSON Schema.
//! - Both stages validate returned keys, enums, and coverage independently of
//!   schema enforcement and execute sequentially (`concurrency = 1`).

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::{Read, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub const CHECK_REASONING_EFFORT: &str = "low";
pub const CHECK_TOOL_THINKING_BUDGET: u32 = 2048;
pub const CHECK_FINAL_THINKING_BUDGET: u32 = 4096;
pub const CHECK_MAX_TOOL_TURNS: usize = 4;
pub const CHECK_MAX_CALLS_PER_TURN: usize = 8;
pub const CHECK_PER_CALL_OUTPUT_CHARS: usize = 8_000;
pub const CHECK_PER_ROUND_OUTPUT_CHARS: usize = 24_000;

pub const HARM_REASONING_EFFORT: &str = "off";
pub const HARM_THINKING_BUDGET: u32 = 0;
pub const HARM_TEMPERATURE: f64 = 0.0;

const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(10);
const COMPLETION_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const GIT_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_HTTP_BODY_BYTES: u64 = 8 * 1024 * 1024;
const MAX_FILE_READ_BYTES: u64 = 2 * 1024 * 1024;
const MAX_GREP_FILE_BYTES: u64 = MAX_FILE_READ_BYTES;
const MAX_WALK_ENTRIES: usize = 5_000;
const DEFAULT_READ_LINES: usize = 200;
const MAX_READ_LINES: usize = 400;
const CAT_FILE_BATCH_CHUNK: usize = 64;

/// Strictly validated `Stage::Check` answer returned by local oMLX.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalCheckAnswer {
    pub holds: String,
    pub cause: String,
    pub intent: String,
    pub quote: String,
    pub source: String,
    pub why: String,
    pub since_review: Option<String>,
    pub reviewed_quote: String,
    pub reviewed_source: String,
}

/// Strictly validated `Stage::Harm` answer returned by local oMLX.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalHarmAnswer {
    pub key: String,
    pub harm: String,
    pub because: String,
}

/// Strictly validated re-review standing answer returned by local oMLX.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalStandingAnswer {
    pub key: String,
    pub standing: String,
    pub quote: String,
    pub source: String,
    pub why: String,
}

/// Resolved loopback oMLX client for local Change Review stages.
#[derive(Clone)]
pub struct LocalOmlxClient {
    endpoint: String,
    model: String,
    api_key: Option<String>,
    extra_redaction_keys: Vec<String>,
    lock_dir: Option<PathBuf>,
    legacy_lock_dir: Option<PathBuf>,
}

impl std::fmt::Debug for LocalOmlxClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalOmlxClient")
            .field("endpoint", &self.redact(&self.endpoint))
            .field("model", &self.redact(&self.model))
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("extra_redaction_keys_count", &self.extra_redaction_keys.len())
            .field("lock_dir", &self.lock_dir)
            .field("legacy_lock_dir", &self.legacy_lock_dir)
            .finish()
    }
}

impl LocalOmlxClient {
    pub fn new(endpoint: &str, model: String, api_key: Option<String>) -> Result<Self, String> {
        let endpoint = normalize_loopback_endpoint(endpoint).ok_or_else(|| {
            "Invalid local oMLX endpoint: must be a loopback http:// URL with no credentials or path (e.g. http://127.0.0.1:8989)."
                .to_owned()
        })?;
        let model = model.trim().to_owned();
        if model.is_empty() || model.starts_with('-') || model.chars().any(char::is_control) {
            return Err("Invalid local oMLX model ID.".to_owned());
        }
        let api_key = api_key
            .map(|k| k.trim().to_owned())
            .filter(|k| !k.is_empty() && !k.chars().any(char::is_control));
        Ok(Self {
            endpoint,
            model,
            api_key,
            extra_redaction_keys: Vec::new(),
            lock_dir: None,
            legacy_lock_dir: None,
        })
    }

    /// Register additional secret values (e.g. un-scrubbed legacy config,
    /// environment, or `~/.omlx` settings-file keys) to redact alongside the
    /// active bearer key in a single merged pass BEFORE diagnostic truncation.
    pub(crate) fn with_extra_redaction_keys(
        mut self,
        keys: impl IntoIterator<Item = String>,
    ) -> Self {
        for key in keys {
            let trimmed = key.trim();
            if !trimmed.is_empty()
                && self.api_key.as_deref() != Some(trimmed)
                && !self.extra_redaction_keys.iter().any(|existing| existing == trimmed)
            {
                self.extra_redaction_keys.push(trimmed.to_owned());
            }
        }
        self
    }

    /// Configure a directory for cross-process advisory lock files enforcing
    /// `concurrency = 1` across simultaneous reviews targeting this endpoint.
    pub fn with_lock_dir(mut self, dir: PathBuf) -> Self {
        self.lock_dir = Some(dir);
        self
    }

    /// Configure an optional secondary profile-local lock directory acquired
    /// after the primary shared lock so newly installed binaries still
    /// serialize against pre-upgrade binaries running on the same profile (F13).
    pub fn with_legacy_lock_dir(mut self, dir: PathBuf) -> Self {
        self.legacy_lock_dir = Some(dir);
        self
    }

    fn with_endpoint_lock<T>(
        &self,
        cancel: Option<&AtomicBool>,
        f: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let is_cancelled = || cancel.is_some_and(|flag| flag.load(Ordering::Relaxed));
        let mem_mutex = endpoint_mutex(&self.endpoint);
        let _mem_guard = loop {
            if is_cancelled() {
                return Err("Review cancelled.".to_owned());
            }
            match mem_mutex.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        };
        let primary_filename = canonical_lock_filename(&self.endpoint);
        let primary_path = self.lock_dir.as_deref().map(|dir| dir.join(&primary_filename));
        let _file_guard = match self.lock_dir.as_deref() {
            Some(dir) => Some(acquire_lock_file_at(dir, &primary_filename, cancel)?),
            None => None,
        };
        // Acquire optional intermediate shared compatibility lock for hosts
        // like `127.0.0.2` that prior release `20aa81f4` locked under
        // `<lock_dir>/omlx-127_0_0_2_<port>.lock` (F8/F13). Acquired strictly
        // after the primary shared lock so deadlocks are impossible.
        let _prior_shared_guard = match self.lock_dir.as_deref() {
            Some(dir) => {
                let prior_filename = prior_shared_lock_filename(&self.endpoint);
                if prior_filename != primary_filename {
                    Some(acquire_lock_file_at(dir, &prior_filename, cancel)?)
                } else {
                    None
                }
            }
            None => None,
        };
        // Acquire secondary legacy profile lock AFTER the shared locks
        // (strict global lock ordering prevents deadlocks against both new and
        // pre-upgrade processes, F13).
        let _legacy_guard = match self.legacy_lock_dir.as_deref() {
            Some(dir) => {
                let legacy_filename = legacy_lock_filename(&self.endpoint);
                if primary_path.as_deref() != Some(&dir.join(&legacy_filename)) {
                    Some(acquire_lock_file_at(dir, &legacy_filename, cancel)?)
                } else {
                    None
                }
            }
            None => None,
        };
        if is_cancelled() {
            return Err("Review cancelled.".to_owned());
        }
        f()
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Redact the bearer key (and any registered secondary credentials) from
    /// raw and nested JSON-escaped text in a single merged pass BEFORE any
    /// truncation so overlapping keys never expose tails and no key can
    /// straddle a truncation boundary, while leaving unrelated escapes intact.
    pub(crate) fn redact(&self, text: &str) -> String {
        let mut secrets: Vec<&str> = Vec::with_capacity(1 + self.extra_redaction_keys.len());
        if let Some(key) = self.api_key.as_deref().filter(|k| !k.is_empty()) {
            secrets.push(key);
        }
        for key in &self.extra_redaction_keys {
            if !key.is_empty() {
                secrets.push(key.as_str());
            }
        }
        redact_secrets_from_text(text, &secrets)
    }

    fn http_agent(&self, timeout: Duration) -> ureq::Agent {
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .proxy(None)
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_global(Some(timeout))
            .user_agent(concat!("Tempest/", env!("CARGO_PKG_VERSION")))
            .build()
            .new_agent()
    }

    fn get_json(&self, path: &str, timeout: Duration) -> Result<Value, String> {
        let url = format!("{}{path}", self.endpoint);
        let agent = self.http_agent(timeout);
        let mut req = agent.get(&url).header("Accept", "application/json");
        if let Some(key) = &self.api_key {
            req = req.header("Authorization", &format!("Bearer {key}"));
        }
        let mut response =
            req.call().map_err(|err| self.redact(&format!("could not reach {url}: {err}")))?;
        self.read_json_response(&url, &mut response)
    }

    fn post_json(&self, path: &str, payload: &Value, timeout: Duration) -> Result<Value, String> {
        let url = format!("{}{path}", self.endpoint);
        let agent = self.http_agent(timeout);
        let mut req = agent
            .post(&url)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json");
        if let Some(key) = &self.api_key {
            req = req.header("Authorization", &format!("Bearer {key}"));
        }
        let mut response = req
            .send_json(payload)
            .map_err(|err| self.redact(&format!("request to {url} failed: {err}")))?;
        self.read_json_response(&url, &mut response)
    }

    fn read_json_response(
        &self,
        url: &str,
        response: &mut ureq::http::Response<ureq::Body>,
    ) -> Result<Value, String> {
        let status = response.status().as_u16();
        if (300..=399).contains(&status) {
            return Err(self.redact(&format!("refused HTTP {status} redirect from {url}")));
        }
        let body =
            response.body_mut().with_config().limit(MAX_HTTP_BODY_BYTES).read_to_string().map_err(
                |err| self.redact(&format!("failed to read response from {url}: {err}")),
            )?;
        if status == 401 || status == 403 {
            return Err(self.redact(&format!("authentication rejected (HTTP {status}) by {url}")));
        }
        if !(200..300).contains(&status) {
            // Redact the full body (including JSON-unescaped error strings) BEFORE
            // truncating so a key can never straddle the truncation boundary.
            let redacted_body = self.redact(body.trim());
            let snippet = truncate_chars(&redacted_body, 240);
            return Err(self.redact(&format!("HTTP {status} from {url}: {snippet}")));
        }
        serde_json::from_str(&body)
            .map_err(|err| self.redact(&format!("invalid JSON from {url}: {err}")))
    }

    /// Preflight `GET /v1/models/status` to verify oMLX is reachable and can
    /// serve the configured model (including `model_alias` / `additional_aliases`).
    /// Redacts the bearer key BEFORE truncating model error messages (F20).
    pub fn preflight(&self) -> Result<(), String> {
        let value = self.get_json("/v1/models/status", PREFLIGHT_TIMEOUT)?;
        validate_model_status_with_redactor(&value, &self.model, &self.endpoint, |s| self.redact(s))
            .map_err(|e| self.redact(&e))
    }

    /// Run one `Stage::Check` batch sequentially on local oMLX using the
    /// caller-built `route` prompt, bounded read-only `base/`/`head/` (and
    /// optional `reviewed/`) tools, fixed-key JSON Schema, and post-tool
    /// `role: "user"` synthesis message.
    pub fn run_check_batch(
        &self,
        tools_exec: &LocalSnapshotTools,
        initial_prompt: &str,
        expected_keys: &[String],
        is_rereview: bool,
        cancel: Option<&AtomicBool>,
    ) -> Result<HashMap<String, LocalCheckAnswer>, String> {
        self.with_endpoint_lock(cancel, || {
            self.run_check_batch_inner(
                tools_exec,
                initial_prompt,
                expected_keys,
                is_rereview,
                cancel,
            )
        })
        .map(|mut map| {
            for ans in map.values_mut() {
                ans.quote = self.redact(&ans.quote);
                ans.source = self.redact(&ans.source);
                ans.why = self.redact(&ans.why);
                ans.reviewed_quote = self.redact(&ans.reviewed_quote);
                ans.reviewed_source = self.redact(&ans.reviewed_source);
            }
            map
        })
        .map_err(|e| self.redact(&e))
    }

    fn run_check_batch_inner(
        &self,
        tools_exec: &LocalSnapshotTools,
        initial_prompt: &str,
        expected_keys: &[String],
        is_rereview: bool,
        cancel: Option<&AtomicBool>,
    ) -> Result<HashMap<String, LocalCheckAnswer>, String> {
        if expected_keys.is_empty() {
            return Ok(HashMap::new());
        }
        let messages = self.run_tool_loop(tools_exec, initial_prompt, cancel)?;
        let content = self.run_synthesis_turn(
            messages,
            &synthesis_user_message(expected_keys, is_rereview),
            check_response_format(expected_keys, is_rereview),
            "Stage::Check",
            cancel,
        )?;
        validate_check_response(&content, expected_keys, is_rereview)
    }

    /// Run one re-review standing-finding check batch sequentially on local oMLX
    /// using bounded read-only `base/`/`reviewed/`/`head/` tools, fixed-key JSON
    /// Schema, and an explicit `role: "user"` synthesis message.
    pub fn run_standing_batch(
        &self,
        tools_exec: &LocalSnapshotTools,
        initial_prompt: &str,
        expected_keys: &[String],
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<LocalStandingAnswer>, String> {
        self.with_endpoint_lock(cancel, || {
            self.run_standing_batch_inner(tools_exec, initial_prompt, expected_keys, cancel)
        })
        .map(|mut items| {
            // Redact bearer key from successful standing answers too so no
            // credential can ever be written into the saved review report (F10).
            for ans in &mut items {
                ans.quote = self.redact(&ans.quote);
                ans.source = self.redact(&ans.source);
                ans.why = self.redact(&ans.why);
            }
            items
        })
        .map_err(|e| self.redact(&e))
    }

    fn run_standing_batch_inner(
        &self,
        tools_exec: &LocalSnapshotTools,
        initial_prompt: &str,
        expected_keys: &[String],
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<LocalStandingAnswer>, String> {
        if expected_keys.is_empty() {
            return Ok(Vec::new());
        }
        let messages = self.run_tool_loop(tools_exec, initial_prompt, cancel)?;
        let content = self.run_synthesis_turn(
            messages,
            &standing_synthesis_user_message(expected_keys),
            standing_response_format(expected_keys),
            "standing check",
            cancel,
        )?;
        validate_standing_response(&content, expected_keys)
    }

    fn run_tool_loop(
        &self,
        tools_exec: &LocalSnapshotTools,
        initial_prompt: &str,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<Value>, String> {
        let tool_defs = check_tool_definitions(tools_exec.has_reviewed());
        let mut messages = vec![json!({
            "role": "user",
            "content": initial_prompt,
        })];

        for _turn in 0..CHECK_MAX_TOOL_TURNS {
            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return Err("Review cancelled.".to_owned());
            }
            let payload = json!({
                "model": self.model,
                "messages": messages,
                "tools": tool_defs,
                "tool_choice": "auto",
                "temperature": 0.0,
                "reasoning_effort": CHECK_REASONING_EFFORT,
                "thinking_budget": CHECK_TOOL_THINKING_BUDGET,
                "max_tokens": 4096,
            });
            let reply = self.post_json("/v1/chat/completions", &payload, COMPLETION_TIMEOUT)?;
            let assistant = extract_assistant_turn(&reply)?;

            if !assistant.tool_calls.is_empty() {
                messages.push(assistant.raw_message);
                const SKIP_BUDGET_MSG: &str = "Tool call skipped: per-round output budget reached.";
                const SKIP_MAX_CALLS_MSG: &str =
                    "Tool call skipped: exceeded max_calls_per_turn (8).";
                let skip_reserve_each = SKIP_BUDGET_MSG.len().max(SKIP_MAX_CALLS_MSG.len());
                let total_calls = assistant.tool_calls.len();
                let mut round_chars = 0usize;
                for (idx, call) in assistant.tool_calls.iter().enumerate() {
                    let remaining = CHECK_PER_ROUND_OUTPUT_CHARS.saturating_sub(round_chars);
                    let future_calls = total_calls.saturating_sub(idx + 1);
                    let reserve_for_future = future_calls.saturating_mul(skip_reserve_each);
                    let usable = remaining.saturating_sub(reserve_for_future);
                    let bounded = if idx >= CHECK_MAX_CALLS_PER_TURN {
                        truncate_chars(SKIP_MAX_CALLS_MSG, remaining)
                    } else if usable <= skip_reserve_each {
                        truncate_chars(SKIP_BUDGET_MSG, remaining)
                    } else {
                        let raw_output = tools_exec.execute(&call.name, &call.arguments);
                        let limit = CHECK_PER_CALL_OUTPUT_CHARS.min(usable);
                        truncate_chars(&raw_output, limit)
                    };
                    round_chars += bounded.chars().count();
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": call.id,
                        "name": call.name,
                        "content": bounded,
                    }));
                }
                continue;
            }

            if assistant.content.as_deref().is_some_and(|c| !c.trim().is_empty()) {
                messages.push(assistant.raw_message);
            }
            break;
        }
        Ok(messages)
    }

    /// Always run a dedicated final synthesis turn with an explicit `role: "user"`
    /// message, `CHECK_FINAL_THINKING_BUDGET` (`4096`), fixed-key JSON Schema,
    /// and no tool definitions—even when the model emitted no tool calls on turn 0.
    fn run_synthesis_turn(
        &self,
        mut messages: Vec<Value>,
        synthesis_prompt: &str,
        response_format: Value,
        stage_label: &str,
        cancel: Option<&AtomicBool>,
    ) -> Result<String, String> {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err("Review cancelled.".to_owned());
        }
        messages.push(json!({
            "role": "user",
            "content": synthesis_prompt,
        }));

        let final_payload = json!({
            "model": self.model,
            "messages": messages,
            "temperature": 0.0,
            "reasoning_effort": CHECK_REASONING_EFFORT,
            "thinking_budget": CHECK_FINAL_THINKING_BUDGET,
            "response_format": response_format,
            "max_tokens": 4096,
        });
        let final_reply =
            self.post_json("/v1/chat/completions", &final_payload, COMPLETION_TIMEOUT)?;
        let final_turn = extract_assistant_turn(&final_reply)?;
        final_turn
            .content
            .ok_or_else(|| format!("Local oMLX returned an empty {stage_label} reply."))
    }

    /// Run one `Stage::Harm` batch directly on local oMLX with
    /// `reasoning_effort = "off"`, `thinking_budget = 0`, `temperature = 0.0`,
    /// and fixed-key JSON Schema, followed by independent validation.
    pub fn run_harm_batch(
        &self,
        prompt_text: &str,
        expected_keys: &[String],
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<LocalHarmAnswer>, String> {
        self.with_endpoint_lock(cancel, || self.run_harm_batch_inner(prompt_text, expected_keys))
            .map(|mut items| {
                for ans in &mut items {
                    ans.because = self.redact(&ans.because);
                }
                items
            })
            .map_err(|e| self.redact(&e))
    }

    fn run_harm_batch_inner(
        &self,
        prompt_text: &str,
        expected_keys: &[String],
    ) -> Result<Vec<LocalHarmAnswer>, String> {
        if expected_keys.is_empty() {
            return Ok(Vec::new());
        }
        let payload = json!({
            "model": self.model,
            "messages": [
                {
                    "role": "user",
                    "content": prompt_text,
                }
            ],
            "temperature": HARM_TEMPERATURE,
            "reasoning_effort": HARM_REASONING_EFFORT,
            "thinking_budget": HARM_THINKING_BUDGET,
            "response_format": harm_response_format(expected_keys),
            "max_tokens": 2048,
        });
        let reply = self.post_json("/v1/chat/completions", &payload, COMPLETION_TIMEOUT)?;
        let assistant = extract_assistant_turn(&reply)?;
        let content = assistant
            .content
            .as_deref()
            .ok_or_else(|| "Local oMLX returned an empty Stage::Harm reply.".to_owned())?;
        validate_harm_response(content, expected_keys)
    }
}

/// Canonical lock key collapsing equivalent loopback spellings (`localhost`,
/// `127.0.0.1`, `[::1]`, and omitted vs explicit `:80` default port) onto one
/// shared mutex and advisory lock file (F12/F15).
pub fn canonical_endpoint_lock_key(endpoint: &str) -> String {
    let normalized = normalize_loopback_endpoint(endpoint).unwrap_or_else(|| endpoint.to_owned());
    let authority = normalized.strip_prefix("http://").unwrap_or(&normalized);
    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        match after_open.split_once(']') {
            Some((ipv6, tail)) => {
                let port = tail.strip_prefix(':').and_then(|p| p.parse::<u16>().ok()).unwrap_or(80);
                (format!("[{ipv6}]"), port)
            }
            None => (authority.to_owned(), 80),
        }
    } else {
        match authority.split_once(':') {
            Some((h, p)) => (h.to_owned(), p.parse::<u16>().ok().unwrap_or(80)),
            None => (authority.to_owned(), 80),
        }
    };
    let bare_host = host.trim_start_matches('[').trim_end_matches(']');
    let is_loopback = bare_host.eq_ignore_ascii_case("localhost")
        || bare_host.parse::<std::net::IpAddr>().is_ok_and(|ip| {
            ip.is_loopback()
                || match ip {
                    std::net::IpAddr::V6(v6) => {
                        v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
                    }
                    std::net::IpAddr::V4(_) => false,
                }
        });
    let canonical_host = if is_loopback { "loopback" } else { &host };
    format!("{canonical_host}:{port}")
}

fn canonical_lock_filename(endpoint: &str) -> String {
    let key = canonical_endpoint_lock_key(endpoint);
    let slug: String =
        key.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    format!("omlx-{slug}.lock")
}

/// Shared lock filename used by `20aa81f4` before non-`127.0.0.1` loopback
/// addresses (`127.0.0.2`, etc.) were folded into `"loopback"` (F8/F13).
/// Returns the same filename as `canonical_lock_filename` for `localhost`,
/// `127.0.0.1`, and `[::1]` so no extra lock file is created in the common case.
fn prior_shared_lock_filename(endpoint: &str) -> String {
    let trimmed = endpoint.trim();
    let without_scheme = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("HTTP://"))
        .unwrap_or(trimmed);
    let authority = without_scheme.trim_end_matches('/');
    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        match after_open.split_once(']') {
            Some((ipv6, tail)) => {
                let port = tail.strip_prefix(':').and_then(|p| p.parse::<u16>().ok()).unwrap_or(80);
                (format!("[{ipv6}]"), port)
            }
            None => (authority.to_owned(), 80),
        }
    } else {
        match authority.split_once(':') {
            Some((h, p)) => (h.to_owned(), p.parse::<u16>().ok().unwrap_or(80)),
            None => (authority.to_owned(), 80),
        }
    };
    let prior_host = if matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]") {
        "loopback"
    } else {
        &host
    };
    let key = format!("{prior_host}:{port}");
    let slug: String =
        key.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    format!("omlx-{slug}.lock")
}

/// Legacy pre-upgrade lock filename (`omlx-<raw_endpoint_slug>.lock`) used in
/// `<profile>/locks/` so new processes serialize against already-running older
/// binaries during an upgrade window (F13).
fn legacy_lock_filename(endpoint: &str) -> String {
    let slug: String =
        endpoint.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    format!("omlx-{slug}.lock")
}

/// Process-wide per-endpoint mutex ensuring `concurrency = 1` across threads
/// targeting the same local oMLX server.
fn endpoint_mutex(endpoint: &str) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    let key = canonical_endpoint_lock_key(endpoint);
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
}

/// Cross-process advisory lock file enforcing `concurrency = 1` across
/// simultaneous reviews (e.g. app auto-review + CLI review) targeting the same
/// local oMLX endpoint. Fails closed if the lock file cannot be created/locked,
/// and observes `cancel` while waiting so cancelled reviews do not run.
#[cfg(unix)]
fn acquire_lock_file_at(
    lock_dir: &Path,
    filename: &str,
    cancel: Option<&AtomicBool>,
) -> Result<std::fs::File, String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(lock_dir)
        .map_err(|e| format!("Failed to create local oMLX lock directory: {e}"))?;
    let lock_path = lock_dir.join(filename);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&lock_path)
        .map_err(|e| format!("Failed to open local oMLX lock file: {e}"))?;
    loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err("Review cancelled.".to_owned());
        }
        // SAFETY: `file` holds a live file descriptor to the advisory lock file.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(file);
        }
        let err = std::io::Error::last_os_error();
        if matches!(err.kind(), std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock) {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        return Err(format!("Failed to acquire local oMLX endpoint lock: {err}"));
    }
}

#[cfg(not(unix))]
fn acquire_lock_file_at(
    _lock_dir: &Path,
    _filename: &str,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err("Review cancelled.".to_owned());
    }
    Ok(())
}

/// Decode one layer of RFC 8259 JSON string escapes (`\"`, `\\`, `\/`, `\b`,
/// `\f`, `\n`, `\r`, `\t`, `\uXXXX`, and UTF-16 surrogate pairs), returning the
/// decoded string and `(decoded_byte_start, input_byte_start, input_byte_end)`
/// spans for each decoded character.
fn decode_one_json_escape_layer(input: &str) -> (String, Vec<(usize, usize, usize)>) {
    let parse_hex_u16 = |bytes: &[u8], start: usize| -> Option<u16> {
        let hex_str = std::str::from_utf8(bytes.get(start..start + 4)?).ok()?;
        u16::from_str_radix(hex_str, 16).ok()
    };
    let mut decoded = String::with_capacity(input.len());
    let mut spans: Vec<(usize, usize, usize)> = Vec::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let orig_start = i;
        let ch = if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'"' => {
                    i += 2;
                    '"'
                }
                b'\\' => {
                    i += 2;
                    '\\'
                }
                b'/' => {
                    i += 2;
                    '/'
                }
                b'b' => {
                    i += 2;
                    '\u{0008}'
                }
                b'f' => {
                    i += 2;
                    '\u{000C}'
                }
                b'n' => {
                    i += 2;
                    '\n'
                }
                b'r' => {
                    i += 2;
                    '\r'
                }
                b't' => {
                    i += 2;
                    '\t'
                }
                b'u' => {
                    if let Some(code) = parse_hex_u16(bytes, i + 2) {
                        if (0xD800..=0xDBFF).contains(&code)
                            && bytes.get(i + 6..i + 8) == Some(b"\\u")
                            && let Some(low) = parse_hex_u16(bytes, i + 8)
                            && (0xDC00..=0xDFFF).contains(&low)
                            && let Some(c) = char::from_u32(
                                0x10000
                                    + (((u32::from(code) - 0xD800) << 10)
                                        | (u32::from(low) - 0xDC00)),
                            )
                        {
                            i += 12;
                            c
                        } else if let Some(c) = char::from_u32(u32::from(code)) {
                            i += 6;
                            c
                        } else {
                            let c = input[i..].chars().next().unwrap();
                            i += c.len_utf8();
                            c
                        }
                    } else {
                        let c = input[i..].chars().next().unwrap();
                        i += c.len_utf8();
                        c
                    }
                }
                _ => {
                    let c = input[i..].chars().next().unwrap();
                    i += c.len_utf8();
                    c
                }
            }
        } else {
            let c = input[i..].chars().next().unwrap();
            i += c.len_utf8();
            c
        };
        let dec_start = decoded.len();
        decoded.push(ch);
        spans.push((dec_start, orig_start, i));
    }
    (decoded, spans)
}

/// Map a byte range `[start, end)` in a decoded string back through its
/// `(decoded_byte_start, prev_start, prev_end)` span table.
fn map_byte_range_through_spans(
    spans: &[(usize, usize, usize)],
    start: usize,
    end: usize,
) -> (usize, usize) {
    let first_idx = spans
        .binary_search_by_key(&start, |&(ds, _, _)| ds)
        .unwrap_or_else(|idx| idx.saturating_sub(1));
    let last_idx = spans
        .binary_search_by_key(&end, |&(ds, _, _)| ds)
        .unwrap_or_else(|idx| idx)
        .saturating_sub(1);
    (spans[first_idx].1, spans[last_idx].2)
}

/// Redact one or more secrets from raw and up to 8 nested layers of RFC 8259
/// JSON string escapes in a single merged pass so a shorter overlapping secret
/// can never split a longer secret and leave its tail exposed, while preserving
/// unrelated JSON escape sequences elsewhere in `text`.
pub(crate) fn redact_secrets_from_text(text: &str, secrets: &[&str]) -> String {
    const MAX_JSON_ESCAPE_DECODE_LAYERS: usize = 8;
    let keys: Vec<&str> = secrets.iter().copied().filter(|k| !k.is_empty()).collect();
    if keys.is_empty() || text.is_empty() {
        return text.to_owned();
    }
    let mut intervals: Vec<(usize, usize)> = Vec::new();
    let collect_raw =
        |haystack: &str, spans: Option<&[(usize, usize, usize)]>, out: &mut Vec<(usize, usize)>| {
            for &key in &keys {
                let mut search = 0usize;
                while let Some(rel) = haystack[search..].find(key) {
                    let match_start = search + rel;
                    let match_end = match_start + key.len();
                    let (orig_start, orig_end) = match spans {
                        Some(sp) => map_byte_range_through_spans(sp, match_start, match_end),
                        None => (match_start, match_end),
                    };
                    out.push((orig_start, orig_end));
                    search = match_start
                        + haystack[match_start..].chars().next().map_or(1, char::len_utf8);
                }
            }
        };

    // Layer 0: raw text matches.
    collect_raw(text, None, &mut intervals);

    // Layers 1..=MAX_JSON_ESCAPE_DECODE_LAYERS: iteratively decode nested
    // RFC 8259 JSON escape layers until fixpoint (bounded by the cap) and
    // compose span mappings back to original byte offsets in `text`.
    if text.contains('\\') {
        let mut cur_text = text.to_owned();
        let mut cur_to_orig: Vec<(usize, usize, usize)> =
            text.char_indices().map(|(idx, ch)| (idx, idx, idx + ch.len_utf8())).collect();
        for _ in 0..MAX_JSON_ESCAPE_DECODE_LAYERS {
            let (next_text, layer_spans) = decode_one_json_escape_layer(&cur_text);
            if next_text == cur_text {
                break;
            }
            let composed: Vec<(usize, usize, usize)> = layer_spans
                .iter()
                .map(|&(dec_start, cur_start, cur_end)| {
                    let (orig_start, orig_end) =
                        map_byte_range_through_spans(&cur_to_orig, cur_start, cur_end);
                    (dec_start, orig_start, orig_end)
                })
                .collect();
            collect_raw(&next_text, Some(&composed), &mut intervals);
            cur_text = next_text;
            cur_to_orig = composed;
            if !cur_text.contains('\\') {
                break;
            }
        }
    }

    if intervals.is_empty() {
        return text.to_owned();
    }
    intervals.sort_unstable_by_key(|&(s, e)| (s, e));
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(intervals.len());
    for (s, e) in intervals {
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
        } else {
            merged.push((s, e));
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for (s, e) in merged {
        out.push_str(&text[cursor..s]);
        out.push_str("[REDACTED]");
        cursor = e;
    }
    out.push_str(&text[cursor..]);
    out
}

/// Standalone loopback HTTP URL validator (keeps `local_omlx` a pure leaf
/// module with no edges into `crate::config`).
fn normalize_loopback_endpoint(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let rest = if trimmed
        .as_bytes()
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"http://"))
    {
        &trimmed[7..]
    } else {
        return None;
    };
    let authority = rest.trim_end_matches('/');
    if authority.is_empty()
        || authority.contains('/')
        || authority.contains('?')
        || authority.contains('#')
        || authority.contains('@')
    {
        return None;
    }
    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let (ipv6_str, tail) = after_open.split_once(']')?;
        let addr: std::net::Ipv6Addr = ipv6_str.parse().ok()?;
        if !addr.is_loopback() {
            return None;
        }
        let port = if tail.is_empty() {
            None
        } else {
            let p: u16 = tail.strip_prefix(':')?.parse().ok()?;
            if p == 0 {
                return None;
            }
            Some(p)
        };
        (format!("[{addr}]"), port)
    } else {
        let (host_str, port) = match authority.split_once(':') {
            Some((h, p_str)) => {
                let p: u16 = p_str.parse().ok()?;
                if p == 0 {
                    return None;
                }
                (h, Some(p))
            }
            None => (authority, None),
        };
        let host = if host_str.eq_ignore_ascii_case("localhost") {
            "localhost".to_owned()
        } else {
            let addr: std::net::Ipv4Addr = host_str.parse().ok()?;
            if !addr.is_loopback() {
                return None;
            }
            addr.to_string()
        };
        (host, port)
    };
    Some(match port {
        Some(p) => format!("http://{host}:{p}"),
        None => format!("http://{host}"),
    })
}

/// Resolve the optional oMLX bearer auth key from explicit Tempest config,
/// `OMLX_API_KEY`, or `~/.omlx/{settings,config}.json`.
pub fn resolve_api_key(
    configured: Option<&str>,
    env_key: Option<&str>,
    home: &Path,
) -> Option<String> {
    let clean = |raw: Option<&str>| {
        raw.map(str::trim)
            .filter(|k| !k.is_empty() && !k.chars().any(char::is_control))
            .map(str::to_owned)
    };
    if let Some(key) = clean(configured) {
        return Some(key);
    }
    if let Some(key) = clean(env_key) {
        return Some(key);
    }
    for rel in [".omlx/settings.json", ".omlx/config.json"] {
        let path = home.join(rel);
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let Ok(val) = serde_json::from_slice::<Value>(&bytes) else { continue };
        let found = val
            .get("auth")
            .and_then(|a| a.get("api_key").or_else(|| a.get("apiKey")))
            .and_then(Value::as_str)
            .or_else(|| val.get("api_key").or_else(|| val.get("apiKey")).and_then(Value::as_str));
        if let Some(key) = clean(found) {
            return Some(key);
        }
    }
    None
}

/// Check whether a model entry from `/v1/models/status` matches `model` via its
/// primary identifier (`id`, `model`, `name`) or oMLX alias fields
/// (`model_alias`, `modelAlias`, `additional_aliases`, `additionalAliases`, `aliases`).
fn entry_matches_model(entry: &Value, model: &str) -> bool {
    if entry.as_str() == Some(model) {
        return true;
    }
    for field in ["id", "model", "name", "model_alias", "modelAlias"] {
        if entry.get(field).and_then(Value::as_str) == Some(model) {
            return true;
        }
    }
    for array_field in ["additional_aliases", "additionalAliases", "aliases"] {
        if let Some(items) = entry.get(array_field).and_then(Value::as_array)
            && items.iter().any(|item| item.as_str() == Some(model))
        {
            return true;
        }
    }
    false
}

/// Validate the JSON payload returned by `GET /v1/models/status`.
pub fn validate_model_status(
    status_json: &Value,
    model: &str,
    endpoint: &str,
) -> Result<(), String> {
    validate_model_status_with_redactor(status_json, model, endpoint, str::to_owned)
}

fn validate_model_status_with_redactor(
    status_json: &Value,
    model: &str,
    endpoint: &str,
    redact: impl Fn(&str) -> String,
) -> Result<(), String> {
    let mut matched_entry: Option<&Value> = None;

    if let Some(arr) = status_json
        .get("models")
        .or_else(|| status_json.get("data"))
        .and_then(Value::as_array)
        .or_else(|| status_json.as_array())
    {
        for entry in arr {
            if entry_matches_model(entry, model) {
                matched_entry = Some(entry);
                break;
            }
        }
    } else if let Some(obj) = status_json.as_object() {
        if let Some(entry) = obj.get(model).filter(|v| v.is_object()) {
            matched_entry = Some(entry);
        } else if let Some(models_obj) = obj.get("models").and_then(Value::as_object) {
            if let Some(entry) = models_obj.get(model).filter(|v| v.is_object()) {
                matched_entry = Some(entry);
            } else {
                for entry in models_obj.values() {
                    if entry.is_object() && entry_matches_model(entry, model) {
                        matched_entry = Some(entry);
                        break;
                    }
                }
            }
        } else if entry_matches_model(status_json, model) {
            matched_entry = Some(status_json);
        } else {
            for entry in obj.values() {
                if entry.is_object() && entry_matches_model(entry, model) {
                    matched_entry = Some(entry);
                    break;
                }
            }
        }
    }

    let Some(entry) = matched_entry else {
        return Err(format!("model '{model}' is not available on oMLX at {endpoint}"));
    };

    if entry.get("available").and_then(Value::as_bool) == Some(false) {
        return Err(format!("model '{model}' is marked unavailable on oMLX at {endpoint}"));
    }
    if let Some(err) = entry.get("error").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
        // Redact BEFORE truncating so a bearer key straddling the 120-char
        // boundary can never leave a partial prefix in fallback notes (F20).
        let redacted = redact(err);
        return Err(format!(
            "model '{model}' reported error on oMLX: {}",
            truncate_chars(&redacted, 120)
        ));
    }
    if let Some(state) = entry
        .get("status")
        .or_else(|| entry.get("state"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        && matches!(
            state.as_str(),
            "error"
                | "failed"
                | "unavailable"
                | "missing"
                | "incompatible"
                | "not_found"
                | "corrupt"
        )
    {
        return Err(format!("model '{model}' has status '{state}' on oMLX at {endpoint}"));
    }

    Ok(())
}

/// Explicit `role: "user"` synthesis message appended after tool turns before
/// requesting fixed-key JSON output.
pub fn synthesis_user_message(expected_keys: &[String], is_rereview: bool) -> String {
    let extra = if is_rereview {
        " Include `since_review`, `reviewed_quote`, and `reviewed_source` for every finding."
    } else {
        ""
    };
    format!(
        "You now have all the tool results you need. Do not call any more tools. Synthesize your final verdict and return one JSON object matching the required schema with exactly one entry for each expected finding key: [{}].{extra}",
        expected_keys.join(", ")
    )
}

/// Fixed-key JSON Schema for `Stage::Check` (`minItems = maxItems = expected_keys.len()`,
/// `"key": {"enum": expected_keys}`).
pub fn check_response_format(expected_keys: &[String], is_rereview: bool) -> Value {
    let count = expected_keys.len();
    let mut required =
        vec!["key", "holds", "cause", "intent", "quote", "source", "hand_off", "why"];
    let mut properties = json!({
        "key": { "type": "string", "enum": expected_keys },
        "holds": { "type": "string", "enum": ["yes", "no", "unsure"] },
        "cause": { "type": "string", "enum": ["change", "new_path", "before", "unclear"] },
        "intent": { "type": "string", "enum": ["stated", "none", "required_otherwise"] },
        "quote": { "type": "string" },
        "source": { "type": "string" },
        "hand_off": { "type": "string", "enum": ["fix", "ask", "drop"] },
        "why": { "type": "string" }
    });
    if is_rereview {
        required.extend(["since_review", "reviewed_quote", "reviewed_source"]);
        if let Some(obj) = properties.as_object_mut() {
            obj.insert(
                "since_review".to_owned(),
                json!({ "type": "string", "enum": ["edit", "there_before"] }),
            );
            obj.insert("reviewed_quote".to_owned(), json!({ "type": "string" }));
            obj.insert("reviewed_source".to_owned(), json!({ "type": "string" }));
        }
    }
    json!({
        "type": "json_schema",
        "json_schema": {
            "name": "change_review_check",
            "strict": true,
            "schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["findings"],
                "properties": {
                    "findings": {
                        "type": "array",
                        "minItems": count,
                        "maxItems": count,
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": required,
                            "properties": properties
                        }
                    }
                }
            }
        }
    })
}

/// Explicit `role: "user"` synthesis message appended after tool turns before
/// requesting fixed-key JSON output for re-review standing checks.
pub fn standing_synthesis_user_message(expected_keys: &[String]) -> String {
    format!(
        "You now have all the tool results you need. Do not call any more tools. Synthesize your final standing verdict and return one JSON object matching the required schema with exactly one entry for each expected finding key: [{}].",
        expected_keys.join(", ")
    )
}

/// Fixed-key JSON Schema for re-review standing checks
/// (`minItems = maxItems = expected_keys.len()`, `"key": {"enum": expected_keys}`).
pub fn standing_response_format(expected_keys: &[String]) -> Value {
    let count = expected_keys.len();
    json!({
        "type": "json_schema",
        "json_schema": {
            "name": "change_review_standing",
            "strict": true,
            "schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["findings"],
                "properties": {
                    "findings": {
                        "type": "array",
                        "minItems": count,
                        "maxItems": count,
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["key", "standing", "quote", "source", "why"],
                            "properties": {
                                "key": { "type": "string", "enum": expected_keys },
                                "standing": {
                                    "type": "string",
                                    "enum": ["resolved", "still_present", "cannot_tell"]
                                },
                                "quote": { "type": "string" },
                                "source": { "type": "string" },
                                "why": { "type": "string" }
                            }
                        }
                    }
                }
            }
        }
    })
}

/// Fixed-key JSON Schema for `Stage::Harm` (`minItems = maxItems = expected_keys.len()`,
/// `"key": {"enum": expected_keys}`).
pub fn harm_response_format(expected_keys: &[String]) -> Value {
    let count = expected_keys.len();
    json!({
        "type": "json_schema",
        "json_schema": {
            "name": "change_review_harm",
            "strict": true,
            "schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["findings"],
                "properties": {
                    "findings": {
                        "type": "array",
                        "minItems": count,
                        "maxItems": count,
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["key", "harm", "reach", "because"],
                            "properties": {
                                "key": { "type": "string", "enum": expected_keys },
                                "harm": { "type": "string", "enum": ["serious", "limited"] },
                                "reach": { "type": "string", "enum": ["ordinary", "unusual", "deliberate"] },
                                "because": { "type": "string" }
                            }
                        }
                    }
                }
            }
        }
    })
}

/// Extract the JSON verdict object from `raw`: checks whole reply first
/// (rejecting valid top-level JSON arrays or scalars rather than unwrapping
/// them), then markdown fenced code blocks (preferring blocks containing
/// `"findings"`), before scanning raw balanced braces in surrounding prose.
fn extract_json_object(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
        return if parsed.is_object() {
            Ok(trimmed.to_owned())
        } else {
            Err("Reply root must be a JSON object, not an array or scalar.".to_owned())
        };
    }
    let mut fenced_fallback: Option<String> = None;
    let mut fenced_spans: Vec<(usize, usize)> = Vec::new();
    let mut cursor = 0usize;
    while let Some(fence_rel) = raw[cursor..].find("```") {
        let fence_start = cursor + fence_rel;
        let after_ticks_start = fence_start + 3;
        let Some(nl_rel) = raw[after_ticks_start..].find('\n') else { break };
        let body_start = after_ticks_start + nl_rel + 1;
        let Some(fence_end_rel) = raw[body_start..].find("```") else { break };
        let body_end = body_start + fence_end_rel;
        let span_end = body_end + 3;
        let candidate = raw[body_start..body_end].trim();
        if let Ok(parsed) = serde_json::from_str::<Value>(candidate) {
            if parsed.is_object() {
                if parsed.get("findings").is_some() {
                    return Ok(candidate.to_owned());
                }
                fenced_fallback = Some(candidate.to_owned());
            } else {
                // Only exclude fences whose full body parsed as a non-object JSON
                // value (e.g. a fenced array `[{"findings":...}]` or scalar `1`).
                // Leave non-JSON fences (explanatory prose + JSON, or JSON
                // containing triple backticks inside a string) eligible for the
                // string-aware brace scanner below (F1/F4/F9/F16).
                fenced_spans.push((fence_start, span_end));
            }
        }
        cursor = span_end;
    }
    if let Some(found) = fenced_fallback {
        return Ok(found);
    }

    let bytes = raw.as_bytes();
    let mut start = 0;
    let mut prose_fallback: Option<String> = None;
    while let Some(rel) = raw[start..].find(['{', '[']) {
        let open = start + rel;
        // Skip delimiters inside already-inspected non-object fenced blocks so
        // a fenced array (e.g. ```json\n[{"findings":...}]\n```) is never
        // unwrapped while an unrelated fenced scalar (e.g. ```json\n1\n```)
        // never blocks a valid prose verdict that follows it (F16/F9).
        if let Some(&(_, span_end)) = fenced_spans.iter().find(|&&(s, e)| open >= s && open < e) {
            start = span_end;
            continue;
        }
        let open_byte = bytes[open];
        let close_byte = if open_byte == b'{' { b'}' } else { b']' };
        let mut depth = 0usize;
        let mut in_string = false;
        let mut escape = false;
        let mut matched_end = None;
        for (offset, &b) in bytes[open..].iter().enumerate() {
            if in_string {
                if escape {
                    escape = false;
                } else if b == b'\\' {
                    escape = true;
                } else if b == b'"' {
                    in_string = false;
                }
            } else if b == b'"' {
                in_string = true;
            } else if b == open_byte {
                depth += 1;
            } else if b == close_byte {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    matched_end = Some(open + offset);
                    break;
                }
            }
        }
        if let Some(close) = matched_end {
            let candidate = &raw[open..=close];
            if let Ok(parsed) = serde_json::from_str::<Value>(candidate) {
                if open_byte == b'[' {
                    // Valid top-level JSON array in prose (e.g. `Result follows:
                    // [{"findings":...}]` or `Note [1]: {...}`): skip past the
                    // entire array so array-wrapped verdicts are rejected while
                    // objects after unrelated arrays are still found (F12).
                    start = close + 1;
                    continue;
                }
                if parsed.is_object() {
                    if parsed.get("findings").is_some() {
                        return Ok(candidate.to_owned());
                    }
                    if prose_fallback.is_none() {
                        prose_fallback = Some(candidate.to_owned());
                    }
                    start = close + 1;
                    continue;
                }
            }
        }
        start = open + 1;
    }
    prose_fallback.ok_or_else(|| "Reply does not contain a valid JSON object.".to_owned())
}

fn extract_strict_findings_array<'a>(
    value: &'a Value,
    stage: &str,
) -> Result<&'a Vec<Value>, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| format!("Local {stage} reply root must be a JSON object."))?;
    for key in obj.keys() {
        if key != "findings" {
            return Err(format!(
                "Local {stage} reply contains unexpected top-level field '{key}'."
            ));
        }
    }
    obj.get("findings")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("Local {stage} reply has no 'findings' array."))
}

fn reject_unknown_fields(
    obj: &serde_json::Map<String, Value>,
    allowed: &[&str],
    stage: &str,
    key: &str,
) -> Result<(), String> {
    for field in obj.keys() {
        if !allowed.contains(&field.as_str()) {
            return Err(format!("Local {stage} returned unexpected field '{field}' for {key}."));
        }
    }
    Ok(())
}

/// Validate a local `Stage::Check` JSON reply independently of schema
/// enforcement: exact top-level/item keys (`additionalProperties: false`),
/// required `hand_off`, exact key coverage (no trimming/case-folding), and
/// exact enum strings.
pub fn validate_check_response(
    raw: &str,
    expected_keys: &[String],
    is_rereview: bool,
) -> Result<HashMap<String, LocalCheckAnswer>, String> {
    const BASE_ALLOWED: &[&str] =
        &["key", "holds", "cause", "intent", "quote", "source", "hand_off", "why"];
    const REREVIEW_ALLOWED: &[&str] = &[
        "key",
        "holds",
        "cause",
        "intent",
        "quote",
        "source",
        "hand_off",
        "why",
        "since_review",
        "reviewed_quote",
        "reviewed_source",
    ];
    let allowed = if is_rereview { REREVIEW_ALLOWED } else { BASE_ALLOWED };

    let json_text = extract_json_object(raw)?;
    let value: Value = serde_json::from_str(&json_text)
        .map_err(|e| format!("Local Stage::Check reply is not valid JSON: {e}"))?;
    let findings = extract_strict_findings_array(&value, "Stage::Check")?;

    let expected: HashSet<&str> = expected_keys.iter().map(String::as_str).collect();
    let mut out = HashMap::with_capacity(expected.len());

    for item in findings {
        let obj = item
            .as_object()
            .ok_or_else(|| "Local Stage::Check finding entry is not an object.".to_owned())?;
        let key = require_str(obj, "key")?;
        if !expected.contains(key) {
            return Err(format!("Local Stage::Check returned unexpected key '{key}'."));
        }
        if out.contains_key(key) {
            return Err(format!("Local Stage::Check returned duplicate key '{key}'."));
        }
        reject_unknown_fields(obj, allowed, "Stage::Check", key)?;

        let holds = match require_str(obj, "holds")? {
            v @ ("yes" | "no" | "unsure") => v.to_owned(),
            other => return Err(format!("Invalid holds enum '{other}' for {key}.")),
        };
        let cause = match require_str(obj, "cause")? {
            v @ ("change" | "new_path" | "before" | "unclear") => v.to_owned(),
            other => return Err(format!("Invalid cause enum '{other}' for {key}.")),
        };
        let intent = match require_str(obj, "intent")? {
            v @ ("stated" | "none" | "required_otherwise") => v.to_owned(),
            other => return Err(format!("Invalid intent enum '{other}' for {key}.")),
        };
        let hand_off = require_str(obj, "hand_off")?;
        if !matches!(hand_off, "fix" | "ask" | "drop") {
            return Err(format!("Invalid hand_off enum '{hand_off}' for {key}."));
        }
        let quote = require_str(obj, "quote")?.to_owned();
        let source = require_str(obj, "source")?.to_owned();
        let why = require_str(obj, "why")?.to_owned();

        let (since_review, reviewed_quote, reviewed_source) = if is_rereview {
            let since = match require_str(obj, "since_review")? {
                v @ ("edit" | "there_before") => Some(v.to_owned()),
                other => return Err(format!("Invalid since_review enum '{other}' for {key}.")),
            };
            (
                since,
                require_str(obj, "reviewed_quote")?.to_owned(),
                require_str(obj, "reviewed_source")?.to_owned(),
            )
        } else {
            (None, String::new(), String::new())
        };

        out.insert(
            key.to_owned(),
            LocalCheckAnswer {
                holds,
                cause,
                intent,
                quote,
                source,
                why,
                since_review,
                reviewed_quote,
                reviewed_source,
            },
        );
    }

    if out.len() != expected.len() {
        let mut missing: Vec<&str> =
            expected.iter().copied().filter(|k| !out.contains_key(*k)).collect();
        missing.sort_unstable();
        return Err(format!(
            "Local Stage::Check omitted expected finding key(s): {}.",
            missing.join(", ")
        ));
    }

    Ok(out)
}

/// Validate a local re-review standing JSON reply independently of schema
/// enforcement: exact top-level/item keys, exact key coverage, strict enums.
pub fn validate_standing_response(
    raw: &str,
    expected_keys: &[String],
) -> Result<Vec<LocalStandingAnswer>, String> {
    const ALLOWED: &[&str] = &["key", "standing", "quote", "source", "why"];

    let json_text = extract_json_object(raw)?;
    let value: Value = serde_json::from_str(&json_text)
        .map_err(|e| format!("Local standing check reply is not valid JSON: {e}"))?;
    let findings = extract_strict_findings_array(&value, "standing check")?;

    let expected: HashSet<&str> = expected_keys.iter().map(String::as_str).collect();
    let mut seen: HashSet<&str> = HashSet::with_capacity(expected.len());
    let mut out = Vec::with_capacity(expected.len());

    for item in findings {
        let obj = item
            .as_object()
            .ok_or_else(|| "Local standing check finding entry is not an object.".to_owned())?;
        let key = require_str(obj, "key")?;
        if !expected.contains(key) {
            return Err(format!("Local standing check returned unexpected key '{key}'."));
        }
        if !seen.insert(key) {
            return Err(format!("Local standing check returned duplicate key '{key}'."));
        }
        reject_unknown_fields(obj, ALLOWED, "standing check", key)?;
        let standing = match require_str(obj, "standing")? {
            v @ ("resolved" | "still_present" | "cannot_tell") => v.to_owned(),
            other => return Err(format!("Invalid standing enum '{other}' for {key}.")),
        };
        let quote = require_str(obj, "quote")?.to_owned();
        let source = require_str(obj, "source")?.to_owned();
        let why = require_str(obj, "why")?.to_owned();
        out.push(LocalStandingAnswer { key: key.to_owned(), standing, quote, source, why });
    }

    if seen.len() != expected.len() {
        let mut missing: Vec<&str> =
            expected.iter().copied().filter(|k| !seen.contains(*k)).collect();
        missing.sort_unstable();
        return Err(format!(
            "Local standing check omitted expected finding key(s): {}.",
            missing.join(", ")
        ));
    }

    Ok(out)
}

/// Validate a local `Stage::Harm` JSON reply independently of schema
/// enforcement: exact top-level/item keys (`additionalProperties: false`),
/// exact key coverage (no trimming/case-folding), and exact enum strings.
pub fn validate_harm_response(
    raw: &str,
    expected_keys: &[String],
) -> Result<Vec<LocalHarmAnswer>, String> {
    const ALLOWED: &[&str] = &["key", "harm", "reach", "because"];

    let json_text = extract_json_object(raw)?;
    let value: Value = serde_json::from_str(&json_text)
        .map_err(|e| format!("Local Stage::Harm reply is not valid JSON: {e}"))?;
    let findings = extract_strict_findings_array(&value, "Stage::Harm")?;

    let expected: HashSet<&str> = expected_keys.iter().map(String::as_str).collect();
    let mut seen: HashSet<&str> = HashSet::with_capacity(expected.len());
    let mut out = Vec::with_capacity(expected.len());

    for item in findings {
        let obj = item
            .as_object()
            .ok_or_else(|| "Local Stage::Harm finding entry is not an object.".to_owned())?;
        let key = require_str(obj, "key")?;
        if !expected.contains(key) {
            return Err(format!("Local Stage::Harm returned unexpected key '{key}'."));
        }
        if !seen.insert(key) {
            return Err(format!("Local Stage::Harm returned duplicate key '{key}'."));
        }
        reject_unknown_fields(obj, ALLOWED, "Stage::Harm", key)?;
        let harm = match require_str(obj, "harm")? {
            v @ ("serious" | "limited") => v.to_owned(),
            other => return Err(format!("Invalid harm enum '{other}' for {key}.")),
        };
        let reach = require_str(obj, "reach")?;
        if !matches!(reach, "ordinary" | "unusual" | "deliberate") {
            return Err(format!("Invalid reach enum '{reach}' for {key}."));
        }
        let because = require_str(obj, "because")?.to_owned();
        out.push(LocalHarmAnswer { key: key.to_owned(), harm, because });
    }

    if seen.len() != expected.len() {
        let mut missing: Vec<&str> =
            expected.iter().copied().filter(|k| !seen.contains(*k)).collect();
        missing.sort_unstable();
        return Err(format!(
            "Local Stage::Harm omitted expected finding key(s): {}.",
            missing.join(", ")
        ));
    }

    Ok(out)
}

fn require_str<'a>(
    obj: &'a serde_json::Map<String, Value>,
    field: &str,
) -> Result<&'a str, String> {
    obj.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Missing or non-string field '{field}'."))
}

struct AssistantToolCall {
    id: String,
    name: String,
    arguments: Value,
}

struct AssistantTurn {
    content: Option<String>,
    tool_calls: Vec<AssistantToolCall>,
    raw_message: Value,
}

fn extract_assistant_turn(reply: &Value) -> Result<AssistantTurn, String> {
    let message = reply
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .ok_or_else(|| "oMLX chat completion reply has no choices[0].message.".to_owned())?;

    let content = match message.get("content") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Array(parts)) => {
            let joined: String = parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n");
            (!joined.is_empty()).then_some(joined)
        }
        _ => None,
    };

    let mut tool_calls = Vec::new();
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for (idx, call) in calls.iter().enumerate() {
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("call_{idx}"));
            let func = call.get("function").unwrap_or(call);
            let name = func.get("name").and_then(Value::as_str).unwrap_or_default().to_owned();
            let arguments = match func.get("arguments") {
                Some(Value::String(s)) => serde_json::from_str::<Value>(s)
                    .unwrap_or_else(|_| json!({ "__parse_error": s })),
                Some(other) => other.clone(),
                None => json!({}),
            };
            tool_calls.push(AssistantToolCall { id, name, arguments });
        }
    }

    Ok(AssistantTurn { content, tool_calls, raw_message: message.clone() })
}

/// Tool schema definitions exposed to local `Stage::Check`.
pub fn check_tool_definitions(has_reviewed: bool) -> Value {
    let side_enum =
        if has_reviewed { json!(["base", "reviewed", "head"]) } else { json!(["base", "head"]) };
    let sides_note = if has_reviewed {
        "base/ (before the whole change), reviewed/ (at the earlier review), or head/ (the current worktree)"
    } else {
        "base/ (before the change) or head/ (the current worktree)"
    };
    let diff_props = if has_reviewed {
        json!({
            "path": {
                "type": "string",
                "description": "Relative repository path (optional base/, reviewed/, or head/ prefix is stripped)."
            },
            "from": {
                "type": "string",
                "enum": ["base", "reviewed"],
                "description": "Which snapshot to diff against head (default: base)."
            }
        })
    } else {
        json!({
            "path": {
                "type": "string",
                "description": "Relative repository path (optional base/ or head/ prefix is stripped)."
            }
        })
    };

    json!([
        {
            "type": "function",
            "function": {
                "name": "read_file",
                "description": format!("Read numbered lines from a file in {sides_note}."),
                "parameters": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["path"],
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Relative path, optionally prefixed with base/, reviewed/, or head/."
                        },
                        "side": {
                            "type": "string",
                            "enum": side_enum,
                            "description": "Optional snapshot side when path omits the prefix (defaults to head)."
                        },
                        "start_line": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "1-based first line to read (default 1)."
                        },
                        "end_line": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "1-based last line to read inclusive (default start_line + 199, max 400 lines)."
                        }
                    }
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "grep_code",
                "description": format!("Search for text or a regex pattern across files in {sides_note}."),
                "parameters": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["pattern"],
                    "properties": {
                        "pattern": {
                            "type": "string",
                            "description": "Text or regular expression to search for."
                        },
                        "path": {
                            "type": "string",
                            "description": "Optional relative file or directory scope, optionally prefixed with base/, reviewed/, or head/."
                        },
                        "side": {
                            "type": "string",
                            "enum": side_enum,
                            "description": "Optional snapshot side when path omits the prefix (defaults to head)."
                        },
                        "max_results": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 100,
                            "description": "Maximum matching lines to return (default 40)."
                        }
                    }
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "list_files",
                "description": format!("List files under {sides_note}, optionally filtered by directory path or pattern."),
                "parameters": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Optional relative directory prefix, optionally prefixed with base/, reviewed/, or head/."
                        },
                        "side": {
                            "type": "string",
                            "enum": side_enum,
                            "description": "Optional snapshot side when path omits the prefix (defaults to head)."
                        },
                        "pattern": {
                            "type": "string",
                            "description": "Optional case-insensitive substring filter on file paths."
                        },
                        "max_results": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 200,
                            "description": "Maximum paths to return (default 100)."
                        }
                    }
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "diff_file",
                "description": "Return the unified diff against head for one file path.",
                "parameters": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["path"],
                    "properties": diff_props
                }
            }
        }
    ])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotSide {
    Base,
    Reviewed,
    Head,
}

impl SnapshotSide {
    fn label(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Reviewed => "reviewed",
            Self::Head => "head",
        }
    }
}

/// Bounded, read-only tool executor over `base/` (git commit), optional
/// `reviewed/` (prior review git tree on re-reviews), and `head/` (worktree)
/// with strict path canonicalization blocking `..`, `.git`, and escaping symlinks.
pub struct LocalSnapshotTools {
    worktree: PathBuf,
    canonical_root: PathBuf,
    base: String,
    reviewed_tree: Option<String>,
    git: PathBuf,
}

impl LocalSnapshotTools {
    pub fn new(
        worktree: &Path,
        base: &str,
        reviewed_tree: Option<&str>,
        git: &Path,
    ) -> Result<Self, String> {
        let canonical_root = std::fs::canonicalize(worktree)
            .map_err(|e| format!("Could not resolve worktree root: {e}"))?;
        Ok(Self {
            worktree: worktree.to_path_buf(),
            canonical_root,
            base: base.to_owned(),
            reviewed_tree: reviewed_tree.map(str::to_owned),
            git: git.to_path_buf(),
        })
    }

    pub fn has_reviewed(&self) -> bool {
        self.reviewed_tree.is_some()
    }

    fn git_rev_for_side(&self, side: SnapshotSide) -> Result<&str, String> {
        match side {
            SnapshotSide::Base => Ok(&self.base),
            SnapshotSide::Reviewed => self.reviewed_tree.as_deref().ok_or_else(|| {
                "No earlier reviewed tree is available (this is not a re-review).".to_owned()
            }),
            SnapshotSide::Head => Err("head is read from the worktree.".to_owned()),
        }
    }

    pub fn execute(&self, name: &str, args: &Value) -> String {
        if args.get("__parse_error").is_some() {
            return "Error: tool arguments were not valid JSON.".to_owned();
        }
        let result = match name {
            "read_file" => self.tool_read_file(args),
            "grep_code" => self.tool_grep_code(args),
            "list_files" => self.tool_list_files(args),
            "diff_file" => self.tool_diff_file(args),
            other => Err(format!("Unknown tool '{other}'.")),
        };
        match result {
            Ok(text) => truncate_chars(&text, CHECK_PER_CALL_OUTPUT_CHARS),
            Err(err) => truncate_chars(&format!("Error: {err}"), CHECK_PER_CALL_OUTPUT_CHARS),
        }
    }

    /// Parse `(side, safe_relative_path)` from `path` and optional `side`.
    /// Rejects `..`, absolute paths, backslashes, control chars, `.git`, and
    /// Windows prefixes.
    pub fn parse_side_and_path(
        raw_path: Option<&str>,
        raw_side: Option<&str>,
        allow_empty: bool,
    ) -> Result<(SnapshotSide, String), String> {
        let mut side = match raw_side.map(str::trim) {
            None | Some("") => None,
            Some("base") => Some(SnapshotSide::Base),
            Some("reviewed") => Some(SnapshotSide::Reviewed),
            Some("head") => Some(SnapshotSide::Head),
            Some(other) => {
                return Err(format!(
                    "Invalid side '{other}': expected 'base', 'reviewed', or 'head'."
                ));
            }
        };

        let mut path = raw_path.unwrap_or("").trim().trim_matches('`');
        if path.contains('\0') || path.chars().any(char::is_control) {
            return Err("Path contains invalid control characters.".to_owned());
        }
        if path.contains('\\') {
            return Err("Backslashes are not permitted in paths.".to_owned());
        }

        while let Some(stripped) = path.strip_prefix("./") {
            path = stripped;
        }
        if path == "base" {
            side.get_or_insert(SnapshotSide::Base);
            path = "";
        } else if path == "reviewed" {
            side.get_or_insert(SnapshotSide::Reviewed);
            path = "";
        } else if path == "head" {
            side.get_or_insert(SnapshotSide::Head);
            path = "";
        } else if let Some(rest) = path.strip_prefix("base/") {
            side.get_or_insert(SnapshotSide::Base);
            path = rest;
        } else if let Some(rest) = path.strip_prefix("reviewed/") {
            side.get_or_insert(SnapshotSide::Reviewed);
            path = rest;
        } else if let Some(rest) = path.strip_prefix("head/") {
            side.get_or_insert(SnapshotSide::Head);
            path = rest;
        }

        let resolved_side = side.unwrap_or(SnapshotSide::Head);
        let rel = validate_relative_path(path, allow_empty)?;
        Ok((resolved_side, rel))
    }

    fn resolve_head_path(&self, rel: &str) -> Result<PathBuf, String> {
        let candidate = if rel.is_empty() {
            self.canonical_root.clone()
        } else {
            self.canonical_root.join(rel)
        };
        let canonical = std::fs::canonicalize(&candidate)
            .map_err(|_| format!("Path not found in head/: '{rel}'."))?;
        if !canonical.starts_with(&self.canonical_root) {
            return Err(format!("Access denied: '{rel}' escapes the snapshot root."));
        }
        if let Ok(stripped) = canonical.strip_prefix(&self.canonical_root) {
            for comp in stripped.components() {
                if let Component::Normal(part) = comp
                    && part.to_string_lossy().eq_ignore_ascii_case(".git")
                {
                    return Err("Access denied: '.git' paths are not readable.".to_owned());
                }
            }
        }
        Ok(canonical)
    }

    fn run_git_bytes(&self, args: &[&str], stdin_data: Option<&[u8]>) -> Result<Vec<u8>, String> {
        let mut cmd = Command::new(&self.git);
        cmd.args(args).current_dir(&self.worktree).stdout(Stdio::piped()).stderr(Stdio::piped());
        if stdin_data.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }
        let mut child = cmd.spawn().map_err(|e| format!("git could not be started: {e}"))?;
        if let Some(input) = stdin_data
            && let Some(mut stdin) = child.stdin.take()
        {
            let input_owned = input.to_vec();
            std::thread::spawn(move || {
                let _ = stdin.write_all(&input_owned);
            });
        }
        let mut stdout = child.stdout.take().ok_or_else(|| "git stdout unavailable".to_owned())?;
        let mut stderr = child.stderr.take().ok_or_else(|| "git stderr unavailable".to_owned())?;
        let out_handle = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout.read_to_end(&mut buf);
            buf
        });
        let err_handle = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf);
            buf
        });
        let deadline = Instant::now() + GIT_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = out_handle.join();
                        let _ = err_handle.join();
                        return Err("git timed out.".to_owned());
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(format!("git wait failed: {e}")),
            }
        };
        let out_bytes = out_handle.join().unwrap_or_default();
        let err_bytes = err_handle.join().unwrap_or_default();
        if !status.success() {
            let err_text = String::from_utf8_lossy(&err_bytes);
            return Err(format!("git failed: {}", err_text.trim()));
        }
        Ok(out_bytes)
    }

    fn git_ls_tree_entries(
        &self,
        rev: &str,
        rel: &str,
        recursive: bool,
    ) -> Result<Vec<GitTreeEntry>, String> {
        let mut args = vec!["--literal-pathspecs", "ls-tree"];
        if recursive {
            args.push("-r");
        }
        args.extend(["-l", "-z", rev]);
        if !rel.is_empty() {
            args.push("--");
            args.push(rel);
        }
        let raw = self.run_git_bytes(&args, None)?;
        let mut entries = Vec::new();
        for record in raw.split(|&b| b == 0) {
            if record.is_empty() {
                continue;
            }
            let Some(tab_pos) = record.iter().position(|&b| b == b'\t') else { continue };
            let meta = std::str::from_utf8(&record[..tab_pos]).unwrap_or_default();
            let path = String::from_utf8_lossy(&record[tab_pos + 1..]).into_owned();
            let mut parts = meta.split_whitespace();
            let Some(mode) = parts.next() else { continue };
            let Some(_kind) = parts.next() else { continue };
            let Some(oid) = parts.next() else { continue };
            let Some(size_str) = parts.next() else { continue };
            let size = size_str.parse::<u64>().unwrap_or(u64::MAX);
            entries.push(GitTreeEntry { mode: mode.to_owned(), oid: oid.to_owned(), size, path });
        }
        Ok(entries)
    }

    pub fn read_file(
        &self,
        side: SnapshotSide,
        rel: &str,
        start_line: usize,
        end_line: Option<usize>,
    ) -> Result<String, String> {
        let rel = validate_relative_path(rel, false)?;
        let start = start_line.max(1);
        let end = end_line
            .unwrap_or_else(|| start.saturating_add(DEFAULT_READ_LINES - 1))
            .max(start)
            .min(start.saturating_add(MAX_READ_LINES - 1));

        let text = match side {
            SnapshotSide::Head => {
                let target = self.resolve_head_path(&rel)?;
                let canonical_rel = self.canonical_rel_path(&target)?;
                if !self.is_tracked_in_head(&rel)?
                    || (canonical_rel != rel && !self.is_tracked_in_head(&canonical_rel)?)
                {
                    return Err(format!("Access denied: '{rel}' is not tracked by git in head/."));
                }
                let check_paths = if canonical_rel != rel {
                    vec![rel.clone(), canonical_rel]
                } else {
                    vec![rel.clone()]
                };
                if !self.clean_filtered_paths(&check_paths).is_empty() {
                    return Err(format!(
                        "Access denied: '{rel}' uses a Git clean filter; working-copy contents are not exposed."
                    ));
                }
                let meta = std::fs::metadata(&target)
                    .map_err(|e| format!("Could not stat '{rel}': {e}"))?;
                if !meta.is_file() {
                    return Err(format!("'{rel}' is not a regular file."));
                }
                if meta.len() > MAX_FILE_READ_BYTES {
                    return Err(format!(
                        "'{rel}' exceeds maximum readable size ({MAX_FILE_READ_BYTES} bytes)."
                    ));
                }
                let bytes =
                    std::fs::read(&target).map_err(|e| format!("Could not read '{rel}': {e}"))?;
                if bytes.contains(&0) {
                    return Err(format!("'{rel}' is a binary file."));
                }
                String::from_utf8_lossy(&bytes).into_owned()
            }
            SnapshotSide::Base | SnapshotSide::Reviewed => {
                let rev = self.git_rev_for_side(side)?;
                // Non-recursive lookup avoids walking an entire subtree when a
                // directory path is passed to `read_file`.
                let entries = self.git_ls_tree_entries(rev, &rel, false)?;
                let entry = entries
                    .into_iter()
                    .find(|e| e.path == rel)
                    .ok_or_else(|| format!("Path not found in {}/: '{rel}'.", side.label()))?;
                if entry.mode != "100644" && entry.mode != "100755" {
                    return Err(format!(
                        "Path '{rel}' in {}/ is not a regular file (mode {}).",
                        side.label(),
                        entry.mode
                    ));
                }
                if entry.size > MAX_FILE_READ_BYTES {
                    return Err(format!(
                        "'{rel}' in {}/ exceeds maximum readable size ({MAX_FILE_READ_BYTES} bytes).",
                        side.label()
                    ));
                }
                let bytes = self.run_git_bytes(&["cat-file", "blob", &entry.oid], None)?;
                if bytes.contains(&0) {
                    return Err(format!("'{rel}' in {}/ is a binary file.", side.label()));
                }
                String::from_utf8_lossy(&bytes).into_owned()
            }
        };

        let all_lines: Vec<&str> = text.lines().collect();
        let total = all_lines.len();
        let side_label = side.label();
        if total == 0 {
            return Ok(format!("{side_label}/{rel} (0 lines, empty file)"));
        }
        if start > total {
            return Ok(format!(
                "{side_label}/{rel} has {total} lines (requested start_line={start})."
            ));
        }
        let actual_end = end.min(total);
        let mut out = format!("{side_label}/{rel} (lines {start}..={actual_end} of {total}):\n");
        for (idx, line) in all_lines[start - 1..actual_end].iter().enumerate() {
            let line_no = start + idx;
            let _ = writeln!(out, "{line_no:>5}: {line}");
        }
        Ok(out)
    }

    pub fn list_files(
        &self,
        side: SnapshotSide,
        rel: &str,
        pattern: Option<&str>,
        max_results: usize,
    ) -> Result<String, String> {
        let rel = validate_relative_path(rel, true)?;
        let cap = max_results.clamp(1, 200);
        let filter = pattern.map(|p| p.trim().to_ascii_lowercase()).filter(|p| !p.is_empty());

        let (mut files, walk_truncated) = match side {
            SnapshotSide::Base | SnapshotSide::Reviewed => {
                let rev = self.git_rev_for_side(side)?;
                let mut args =
                    vec!["--literal-pathspecs", "ls-tree", "-r", "-z", "--name-only", rev];
                if !rel.is_empty() {
                    args.push("--");
                    args.push(&rel);
                }
                let raw = self.run_git_bytes(&args, None)?;
                let paths: Vec<String> = raw
                    .split(|&b| b == 0)
                    .filter(|seg| !seg.is_empty())
                    .map(|seg| String::from_utf8_lossy(seg).into_owned())
                    .collect();
                (paths, false)
            }
            SnapshotSide::Head => {
                let _root = self.resolve_head_path(&rel)?;
                let (raw_files, truncated) = self.tracked_head_files(&rel)?;
                // Exclude clean-filtered files and symlinks to untracked or
                // clean-filtered targets from head/ file listings (F13).
                let mut resolved: Vec<(String, String)> = Vec::with_capacity(raw_files.len());
                let mut attr_candidates: Vec<String> = Vec::with_capacity(raw_files.len());
                let mut seen_attr: HashSet<String> = HashSet::with_capacity(raw_files.len());
                for rel_file in raw_files {
                    let Ok(abs) = self.resolve_head_path(&rel_file) else { continue };
                    let Ok(canon_rel) = self.canonical_rel_path(&abs) else { continue };
                    if canon_rel != rel_file
                        && !self.is_tracked_in_head(&canon_rel).unwrap_or(false)
                    {
                        continue;
                    }
                    if seen_attr.insert(rel_file.clone()) {
                        attr_candidates.push(rel_file.clone());
                    }
                    if canon_rel != rel_file && seen_attr.insert(canon_rel.clone()) {
                        attr_candidates.push(canon_rel.clone());
                    }
                    resolved.push((rel_file, canon_rel));
                }
                let filtered = self.clean_filtered_paths(&attr_candidates);
                let visible: Vec<String> = resolved
                    .into_iter()
                    .filter(|(r, c)| !filtered.contains(r) && !filtered.contains(c))
                    .map(|(r, _)| r)
                    .collect();
                (visible, truncated)
            }
        };

        if let Some(pat) = &filter {
            files.retain(|path| path.to_ascii_lowercase().contains(pat));
        }
        files.sort();
        let total = files.len();
        files.truncate(cap);
        let side_label = side.label();
        let scope_label = if rel.is_empty() { "." } else { &rel };
        if files.is_empty() {
            if walk_truncated {
                return Ok(format!(
                    "No files matched under {side_label}/{scope_label} within the first {MAX_WALK_ENTRIES} entries (walk truncated; narrow 'path' to inspect further)."
                ));
            }
            return Ok(format!("No files matched under {side_label}/{scope_label}."));
        }
        let header = if walk_truncated {
            format!(
                "Files in {side_label}/{scope_label} (showing {} matches; directory walk truncated at {MAX_WALK_ENTRIES} entries — narrow 'path' to inspect further):\n",
                files.len()
            )
        } else {
            format!("Files in {side_label}/{scope_label} (showing {} of {total}):\n", files.len())
        };
        let mut out = header;
        for f in files {
            let _ = writeln!(out, "{f}");
        }
        Ok(out)
    }

    pub fn grep_code(
        &self,
        side: SnapshotSide,
        pattern: &str,
        rel: &str,
        max_results: usize,
    ) -> Result<String, String> {
        let pattern = pattern.trim();
        if pattern.is_empty() {
            return Err("grep_code requires a non-empty pattern.".to_owned());
        }
        let rel = validate_relative_path(rel, true)?;
        let cap = max_results.clamp(1, 100);
        let regex = regex::RegexBuilder::new(pattern).size_limit(1 << 20).build().ok();
        let side_label = side.label();

        let (matches, truncated, skipped_oversized, skipped_filtered, scanned) = match side {
            SnapshotSide::Base | SnapshotSide::Reviewed => {
                let rev = self.git_rev_for_side(side)?;
                let all_entries = self.git_ls_tree_entries(rev, &rel, true)?;
                let mut skipped_oversized = 0usize;
                let mut entries: Vec<GitTreeEntry> = Vec::new();
                for entry in all_entries {
                    if entry.mode != "100644" && entry.mode != "100755" {
                        continue;
                    }
                    if entry.size > MAX_GREP_FILE_BYTES {
                        skipped_oversized += 1;
                        continue;
                    }
                    entries.push(entry);
                }
                entries.sort_by(|a, b| a.path.cmp(&b.path));
                let truncated = entries.len() > MAX_WALK_ENTRIES;
                entries.truncate(MAX_WALK_ENTRIES);
                let mut matches = Vec::new();
                let mut scanned = 0usize;
                for chunk in entries.chunks(CAT_FILE_BATCH_CHUNK) {
                    if matches.len() >= cap {
                        break;
                    }
                    let mut stdin_buf = String::new();
                    for entry in chunk {
                        let _ = writeln!(stdin_buf, "{}", entry.oid);
                    }
                    let raw =
                        self.run_git_bytes(&["cat-file", "--batch"], Some(stdin_buf.as_bytes()))?;
                    let blobs = parse_cat_file_batch(&raw, chunk.len());
                    for (entry, blob) in chunk.iter().zip(blobs) {
                        if matches.len() >= cap {
                            break;
                        }
                        scanned += 1;
                        let Some(bytes) = blob else { continue };
                        if bytes.contains(&0) {
                            continue;
                        }
                        let text = String::from_utf8_lossy(bytes);
                        collect_line_matches(
                            &entry.path,
                            &text,
                            pattern,
                            regex.as_ref(),
                            cap,
                            &mut matches,
                        );
                    }
                }
                (matches, truncated, skipped_oversized, 0usize, scanned)
            }
            SnapshotSide::Head => {
                let root = self.resolve_head_path(&rel)?;
                let (mut files, truncated) = if root.is_file() {
                    let canonical_rel = self.canonical_rel_path(&root)?;
                    if !self.is_tracked_in_head(&rel)?
                        || (canonical_rel != rel && !self.is_tracked_in_head(&canonical_rel)?)
                    {
                        return Err(format!(
                            "Access denied: '{rel}' is not tracked by git in head/."
                        ));
                    }
                    (vec![rel.clone()], false)
                } else {
                    self.tracked_head_files(&rel)?
                };
                files.sort();
                // Resolve canonical targets so tracked symlinks cannot bypass
                // tracked-only or clean-filter checks (F2 / F10).
                let mut resolved_entries: Vec<(String, PathBuf, String)> =
                    Vec::with_capacity(files.len());
                let mut attr_candidates: Vec<String> = Vec::with_capacity(files.len());
                let mut seen_attr: HashSet<String> = HashSet::with_capacity(files.len());
                for rel_file in files {
                    let Ok(abs) = self.resolve_head_path(&rel_file) else { continue };
                    let Ok(canon_rel) = self.canonical_rel_path(&abs) else { continue };
                    if canon_rel != rel_file
                        && !self.is_tracked_in_head(&canon_rel).unwrap_or(false)
                    {
                        continue;
                    }
                    if seen_attr.insert(rel_file.clone()) {
                        attr_candidates.push(rel_file.clone());
                    }
                    if canon_rel != rel_file && seen_attr.insert(canon_rel.clone()) {
                        attr_candidates.push(canon_rel.clone());
                    }
                    resolved_entries.push((rel_file, abs, canon_rel));
                }
                let filtered = self.clean_filtered_paths(&attr_candidates);
                let mut matches = Vec::new();
                let mut skipped_oversized = 0usize;
                let mut skipped_filtered = 0usize;
                let mut scanned = 0usize;
                for (rel_file, abs, canon_rel) in resolved_entries {
                    if matches.len() >= cap {
                        break;
                    }
                    if filtered.contains(&rel_file) || filtered.contains(&canon_rel) {
                        skipped_filtered += 1;
                        continue;
                    }
                    let Ok(meta) = std::fs::metadata(&abs) else { continue };
                    if !meta.is_file() {
                        continue;
                    }
                    if meta.len() > MAX_GREP_FILE_BYTES {
                        skipped_oversized += 1;
                        continue;
                    }
                    let Ok(bytes) = std::fs::read(&abs) else { continue };
                    scanned += 1;
                    // Check the entire buffer for NUL bytes, matching `read_file`.
                    if bytes.contains(&0) {
                        continue;
                    }
                    let text = String::from_utf8_lossy(&bytes);
                    collect_line_matches(
                        &rel_file,
                        &text,
                        pattern,
                        regex.as_ref(),
                        cap,
                        &mut matches,
                    );
                }
                (matches, truncated, skipped_oversized, skipped_filtered, scanned)
            }
        };

        let mut note_parts = Vec::new();
        if truncated {
            note_parts.push(format!(
                "search truncated after {scanned} files; narrow 'path' to inspect remaining files"
            ));
        }
        if skipped_oversized > 0 {
            note_parts.push(format!(
                "skipped {skipped_oversized} file(s) larger than {MAX_GREP_FILE_BYTES} bytes"
            ));
        }
        if skipped_filtered > 0 {
            note_parts.push(format!("skipped {skipped_filtered} clean-filtered file(s)"));
        }
        let incomplete_note = (!note_parts.is_empty()).then(|| note_parts.join("; "));

        if matches.is_empty() {
            match incomplete_note {
                Some(note) => {
                    Ok(format!("No matches for '{pattern}' in {side_label}/{rel} ({note})."))
                }
                None => Ok(format!("No matches for '{pattern}' in {side_label}/{rel}.")),
            }
        } else {
            let mut out = matches.join("\n");
            if let Some(note) = incomplete_note
                && matches.len() < cap
            {
                let _ = write!(out, "\n... ({note})");
            }
            Ok(out)
        }
    }

    pub fn diff_file(&self, raw_path: &str, from: SnapshotSide) -> Result<String, String> {
        let (_, rel) = Self::parse_side_and_path(Some(raw_path), None, false)?;
        // Refuse plain directories (while still allowing Git submodules and
        // tracked symlinks whose target is a directory, since Git diffs their
        // single entry/blob rather than expanding directory contents), and
        // refuse clean-filtered files fail-closed so unredacted working-copy
        // changes cannot bypass read_file's clean-filter exclusion (F1/F2/F6).
        let raw_head_path = self.canonical_root.join(&rel);
        let is_symlink = std::fs::symlink_metadata(&raw_head_path)
            .is_ok_and(|meta| meta.file_type().is_symlink());
        if let Ok(target) = self.resolve_head_path(&rel) {
            if !is_symlink && target.is_dir() && !self.is_submodule_in_head(&rel) {
                return Err(format!(
                    "'{rel}' is a directory; diff_file expects a single file path."
                ));
            }
            if !target.is_dir()
                && let Ok(canon_rel) = self.canonical_rel_path(&target)
                && canon_rel != rel
                && self.clean_filtered_paths(std::slice::from_ref(&canon_rel)).contains(&canon_rel)
            {
                return Err(format!(
                    "Access denied: '{rel}' points to a Git clean-filtered file; working-copy diff is not exposed."
                ));
            }
        }
        if self.clean_filtered_paths(std::slice::from_ref(&rel)).contains(&rel) {
            return Err(format!(
                "Access denied: '{rel}' uses a Git clean filter; working-copy diff is not exposed."
            ));
        }
        let rev = match from {
            SnapshotSide::Reviewed => self.git_rev_for_side(SnapshotSide::Reviewed)?,
            SnapshotSide::Base | SnapshotSide::Head => &self.base,
        };
        // Also reject directories that were deleted from the working tree
        // (and therefore absent from head/) by checking whether `rel` is a
        // Git tree (`040000`) in `rev` fail-closed (F19/F23).
        if self.is_tree_in_rev(rev, &rel)? {
            return Err(format!("'{rel}' is a directory; diff_file expects a single file path."));
        }
        let raw = self.run_git_bytes(
            &[
                "--literal-pathspecs",
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-relative",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "-M",
                rev,
                "--",
                &rel,
            ],
            None,
        )?;
        let diff = String::from_utf8_lossy(&raw).into_owned();
        if diff.trim().is_empty() {
            Ok(format!("No diff between {} and head for '{rel}'.", from.label()))
        } else {
            Ok(diff)
        }
    }

    /// Whether `rel` (or its canonical symlink target in `head/`) has a Git
    /// clean/smudge `filter` attribute in `.gitattributes`. Fails closed.
    pub fn is_clean_filtered(&self, rel: &str) -> bool {
        let Ok(rel) = validate_relative_path(rel, false) else {
            return true;
        };
        let mut candidates = vec![rel.clone()];
        if let Ok(target) = self.resolve_head_path(&rel)
            && let Ok(canon_rel) = self.canonical_rel_path(&target)
            && canon_rel != rel
        {
            candidates.push(canon_rel);
        }
        !self.clean_filtered_paths(&candidates).is_empty()
    }

    fn canonical_rel_path(&self, canonical_abs: &Path) -> Result<String, String> {
        let stripped = canonical_abs
            .strip_prefix(&self.canonical_root)
            .map_err(|_| "Access denied: path escapes the snapshot root.".to_owned())?;
        let mut parts = Vec::new();
        for comp in stripped.components() {
            match comp {
                Component::CurDir => {}
                Component::Normal(p) => parts.push(p.to_string_lossy().into_owned()),
                _ => return Err("Access denied: invalid canonical path component.".to_owned()),
            }
        }
        Ok(parts.join("/"))
    }

    /// List Git-tracked files under `rel_scope` in `head/` (including
    /// force-tracked files added with `git add -f`, while excluding untracked
    /// and gitignored files, `.git`, and symlinks escaping `canonical_root`).
    /// Returns `(paths, truncated)`.
    fn tracked_head_files(&self, rel_scope: &str) -> Result<(Vec<String>, bool), String> {
        let mut ls_args = vec!["--literal-pathspecs", "ls-files", "-z"];
        if !rel_scope.is_empty() {
            ls_args.push("--");
            ls_args.push(rel_scope);
        }
        let raw = self.run_git_bytes(&ls_args, None)?;
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut truncated = false;
        for seg in raw.split(|&b| b == 0).filter(|s| !s.is_empty()) {
            let rel = String::from_utf8_lossy(seg).into_owned();
            if seen.len() >= MAX_WALK_ENTRIES {
                truncated = true;
                break;
            }
            if let Ok(abs) = self.resolve_head_path(&rel)
                && abs.is_file()
                && seen.insert(rel.clone())
            {
                out.push(rel);
            }
        }
        Ok((out, truncated))
    }

    /// Whether `rel` is currently tracked in Git's index (`git ls-files`).
    fn is_tracked_in_head(&self, rel: &str) -> Result<bool, String> {
        let raw =
            self.run_git_bytes(&["--literal-pathspecs", "ls-files", "-z", "--", rel], None)?;
        Ok(raw.split(|&b| b == 0).any(|seg| seg == rel.as_bytes()))
    }

    /// Whether `rel` is a Git tree (directory, mode `040000`) in `rev`.
    /// Propagates Git errors so directory checks fail closed.
    fn is_tree_in_rev(&self, rev: &str, rel: &str) -> Result<bool, String> {
        let raw = self
            .run_git_bytes(&["--literal-pathspecs", "ls-tree", "-d", "-z", rev, "--", rel], None)?;
        Ok(raw.split(|&b| b == 0).filter(|seg| !seg.is_empty()).any(|record| {
            let Some(tab) = record.iter().position(|&b| b == b'\t') else { return false };
            let meta = std::str::from_utf8(&record[..tab]).unwrap_or_default();
            let path = &record[tab + 1..];
            path == rel.as_bytes() && meta.starts_with("040000 ")
        }))
    }

    /// Whether `rel` is tracked in Git's index as a gitlink/submodule (`160000`).
    fn is_submodule_in_head(&self, rel: &str) -> bool {
        let Ok(raw) = self
            .run_git_bytes(&["--literal-pathspecs", "ls-files", "--stage", "-z", "--", rel], None)
        else {
            return false;
        };
        raw.split(|&b| b == 0).filter(|seg| !seg.is_empty()).any(|record| {
            let Some(tab) = record.iter().position(|&b| b == b'\t') else { return false };
            let meta = std::str::from_utf8(&record[..tab]).unwrap_or_default();
            let path = &record[tab + 1..];
            path == rel.as_bytes() && meta.starts_with("160000 ")
        })
    }

    /// Return the subset of `paths` that have a Git `filter` attribute set in
    /// `.gitattributes` (clean/smudge filters). Fails CLOSED if `git check-attr`
    /// fails so unredacted working-copy secrets are never exposed.
    fn clean_filtered_paths(&self, paths: &[String]) -> HashSet<String> {
        let mut out_set = HashSet::new();
        if paths.is_empty() {
            return out_set;
        }
        for chunk in paths.chunks(200) {
            let mut args: Vec<&str> =
                vec!["--literal-pathspecs", "check-attr", "-z", "filter", "--"];
            args.extend(chunk.iter().map(String::as_str));
            let Ok(stdout) = self.run_git_bytes(&args, None) else {
                // Fail closed: treat every path in this chunk as clean-filtered.
                out_set.extend(chunk.iter().cloned());
                continue;
            };
            let mut parts = stdout.split(|&b| b == 0);
            let _ = parts.next_back();
            while let (Some(path_b), Some(attr_b), Some(val_b)) =
                (parts.next(), parts.next(), parts.next())
            {
                let Ok(path_s) = std::str::from_utf8(path_b) else { continue };
                let Ok(attr_s) = std::str::from_utf8(attr_b) else { continue };
                let Ok(val_s) = std::str::from_utf8(val_b) else { continue };
                if attr_s == "filter" && !matches!(val_s, "unspecified" | "unset") {
                    out_set.insert(path_s.to_owned());
                }
            }
        }
        out_set
    }

    fn tool_read_file(&self, args: &Value) -> Result<String, String> {
        let raw_path = args.get("path").and_then(Value::as_str);
        let raw_side = args.get("side").and_then(Value::as_str);
        let (side, rel) = Self::parse_side_and_path(raw_path, raw_side, false)?;
        let start_line = args
            .get("start_line")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(1);
        let end_line =
            args.get("end_line").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok());
        self.read_file(side, &rel, start_line, end_line)
    }

    fn tool_grep_code(&self, args: &Value) -> Result<String, String> {
        let pattern = args
            .get("pattern")
            .or_else(|| args.get("query"))
            .and_then(Value::as_str)
            .ok_or_else(|| "grep_code requires 'pattern'.".to_owned())?;
        let raw_path = args.get("path").and_then(Value::as_str);
        let raw_side = args.get("side").and_then(Value::as_str);
        let (side, rel) = Self::parse_side_and_path(raw_path, raw_side, true)?;
        let max_results = args
            .get("max_results")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(40);
        self.grep_code(side, pattern, &rel, max_results)
    }

    fn tool_list_files(&self, args: &Value) -> Result<String, String> {
        let raw_path = args.get("path").and_then(Value::as_str);
        let raw_side = args.get("side").and_then(Value::as_str);
        let (side, rel) = Self::parse_side_and_path(raw_path, raw_side, true)?;
        let pattern = args.get("pattern").and_then(Value::as_str);
        let max_results = args
            .get("max_results")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(100);
        self.list_files(side, &rel, pattern, max_results)
    }

    fn tool_diff_file(&self, args: &Value) -> Result<String, String> {
        let raw_path = args
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| "diff_file requires 'path'.".to_owned())?;
        let from = match args.get("from").and_then(Value::as_str).map(str::trim) {
            None | Some("") | Some("base") => SnapshotSide::Base,
            Some("reviewed") => SnapshotSide::Reviewed,
            Some(other) => {
                return Err(format!(
                    "Invalid 'from' side '{other}': expected 'base' or 'reviewed'."
                ));
            }
        };
        self.diff_file(raw_path, from)
    }
}

struct GitTreeEntry {
    mode: String,
    oid: String,
    size: u64,
    path: String,
}

fn parse_cat_file_batch(raw: &[u8], expected: usize) -> Vec<Option<&[u8]>> {
    let mut out = Vec::with_capacity(expected);
    let mut pos = 0usize;
    while out.len() < expected && pos < raw.len() {
        let Some(nl_rel) = raw[pos..].iter().position(|&b| b == b'\n') else { break };
        let header = std::str::from_utf8(&raw[pos..pos + nl_rel]).unwrap_or_default();
        pos += nl_rel + 1;
        let parts: Vec<&str> = header.split_whitespace().collect();
        if parts.len() == 3
            && parts[1] == "blob"
            && let Ok(size) = parts[2].parse::<usize>()
            && pos + size <= raw.len()
        {
            out.push(Some(&raw[pos..pos + size]));
            pos += size;
            if pos < raw.len() && raw[pos] == b'\n' {
                pos += 1;
            }
        } else {
            out.push(None);
        }
    }
    while out.len() < expected {
        out.push(None);
    }
    out
}

fn collect_line_matches(
    rel_file: &str,
    text: &str,
    pattern: &str,
    regex: Option<&regex::Regex>,
    cap: usize,
    matches: &mut Vec<String>,
) {
    for (idx, line) in text.lines().enumerate() {
        let hit = match regex {
            Some(re) => re.is_match(line),
            None => line.contains(pattern),
        };
        if hit {
            matches.push(format!("{rel_file}:{}:{}", idx + 1, truncate_chars(line, 240)));
            if matches.len() >= cap {
                break;
            }
        }
    }
}

/// Strictly validate a relative snapshot path, blocking `..`, absolute paths,
/// Windows prefixes, control chars, backslashes, and `.git` components.
pub fn validate_relative_path(path: &str, allow_empty: bool) -> Result<String, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return if allow_empty {
            Ok(String::new())
        } else {
            Err("Path must not be empty.".to_owned())
        };
    }
    if trimmed.contains('\0') || trimmed.chars().any(char::is_control) {
        return Err("Path contains control characters.".to_owned());
    }
    if trimmed.contains('\\') {
        return Err("Backslashes are not permitted in paths.".to_owned());
    }
    let mut parts = Vec::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => {
                let s = part.to_string_lossy();
                if s.eq_ignore_ascii_case(".git") {
                    return Err("Access denied: '.git' paths are not readable.".to_owned());
                }
                parts.push(s.into_owned());
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("Access denied: path '{trimmed}' escapes the snapshot root."));
            }
        }
    }
    if parts.is_empty() {
        if allow_empty { Ok(String::new()) } else { Err("Path must not be empty.".to_owned()) }
    } else {
        Ok(parts.join("/"))
    }
}

/// Truncate `text` so the returned string is at most `max_chars` characters
/// INCLUDING any truncation marker.
fn truncate_chars(text: &str, max_chars: usize) -> String {
    const SUFFIX: &str = "\n... (truncated)";
    let suffix_len = SUFFIX.chars().count();
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    if max_chars <= suffix_len {
        return text.chars().take(max_chars).collect();
    }
    let mut out: String = text.chars().take(max_chars - suffix_len).collect();
    out.push_str(SUFFIX);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    type RecordedRequests = Arc<Mutex<Vec<(String, Value)>>>;

    fn sh(dir: &Path, script: &str) {
        let status = Command::new("sh")
            .arg("-c")
            .arg(script)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .status()
            .unwrap();
        assert!(status.success(), "{script}");
    }

    fn git_out(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git").args(args).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn test_repo() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let lines: String = (1..=40).map(|n| format!("line {n}\n")).collect();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), &lines).unwrap();
        sh(dir.path(), "git init -q -b main && git add -A && git commit -q -m base");
        let base = git_out(dir.path(), &["rev-parse", "HEAD"]);
        sh(dir.path(), "git checkout -q -b work");
        std::fs::write(dir.path().join("src/lib.rs"), lines.replace("line 20\n", "line twenty\n"))
            .unwrap();
        std::fs::write(dir.path().join("src/new.rs"), "fn new() {}\n").unwrap();
        sh(dir.path(), "git add -A && git commit -q -m change");
        let edited = std::fs::read_to_string(dir.path().join("src/lib.rs")).unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), edited.replace("line 3\n", "line three\n"))
            .unwrap();
        (dir, base)
    }

    fn start_fake_server(responses: Vec<(u16, String)>) -> (String, RecordedRequests) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded: RecordedRequests = Arc::new(Mutex::new(Vec::new()));
        let recorded_bg = recorded.clone();
        std::thread::spawn(move || {
            for (status, body) in responses {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut header_end = None;
                let mut content_length = 0usize;
                while let Ok(n) = stream.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&buf[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_length = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && buf.len() >= end + content_length
                    {
                        break;
                    }
                }
                let head_str = String::from_utf8_lossy(&buf[..header_end.unwrap_or(buf.len())]);
                let first_line = head_str.lines().next().unwrap_or("").to_owned();
                let req_body = header_end
                    .and_then(|end| serde_json::from_slice::<Value>(&buf[end..]).ok())
                    .unwrap_or(Value::Null);
                recorded_bg.lock().unwrap().push((first_line, req_body));
                let status_line = match status {
                    200 => "200 OK",
                    302 => "302 Found",
                    401 => "401 Unauthorized",
                    500 => "500 Internal Server Error",
                    _ => "200 OK",
                };
                let extra = if status == 302 { "Location: http://127.0.0.1:9999/\r\n" } else { "" };
                let resp = format!(
                    "HTTP/1.1 {status_line}\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), recorded)
    }

    #[test]
    fn fixed_key_schema_enforces_exact_item_count_and_key_enum() {
        let keys = vec!["F1".to_owned(), "F2".to_owned()];
        let check_schema = check_response_format(&keys, false);
        let findings = &check_schema["json_schema"]["schema"]["properties"]["findings"];
        assert_eq!(findings["minItems"], 2);
        assert_eq!(findings["maxItems"], 2);
        assert_eq!(findings["items"]["properties"]["key"]["enum"], json!(["F1", "F2"]));
        assert_eq!(check_schema["json_schema"]["strict"], true);
        assert!(findings["items"]["properties"].get("since_review").is_none());

        let rereview_schema = check_response_format(&keys, true);
        assert!(
            rereview_schema["json_schema"]["schema"]["properties"]["findings"]["items"]["properties"]
                .get("since_review")
                .is_some()
        );

        let harm_schema = harm_response_format(&keys);
        let harm_findings = &harm_schema["json_schema"]["schema"]["properties"]["findings"];
        assert_eq!(harm_findings["minItems"], 2);
        assert_eq!(harm_findings["maxItems"], 2);
        assert_eq!(harm_findings["items"]["properties"]["key"]["enum"], json!(["F1", "F2"]));
        assert_eq!(
            harm_findings["items"]["properties"]["harm"]["enum"],
            json!(["serious", "limited"])
        );
    }

    #[test]
    fn validate_model_status_accepts_model_alias_and_additional_aliases() {
        let status = json!({
            "models": [{
                "id": "mlx-community/Qwen4-35B-A3B-8bit",
                "model_alias": "Qwen4-35B-A3B-8bit",
                "additional_aliases": ["qwen4-local", "q4"],
                "status": "loaded"
            }]
        });
        assert!(
            validate_model_status(
                &status,
                "mlx-community/Qwen4-35B-A3B-8bit",
                "http://127.0.0.1:8989"
            )
            .is_ok()
        );
        assert!(
            validate_model_status(&status, "Qwen4-35B-A3B-8bit", "http://127.0.0.1:8989").is_ok()
        );
        assert!(validate_model_status(&status, "qwen4-local", "http://127.0.0.1:8989").is_ok());
        assert!(validate_model_status(&status, "missing", "http://127.0.0.1:8989").is_err());

        // F11: scalar metadata string matching model name must not pass preflight.
        let failed_meta = json!({
            "requested_model": "Qwen4",
            "status": "failed",
            "error": "load failed"
        });
        assert!(validate_model_status(&failed_meta, "Qwen4", "http://127.0.0.1:8989").is_err());

        // F12: fenced verdict takes precedence over an example `{}` in prose.
        let prose_then_fence = "The empty example is {}. Final answer:\n```json\n{\"findings\":[{\"key\":\"F1\",\"harm\":\"limited\",\"reach\":\"ordinary\",\"because\":\"One view is affected.\"}]}\n```";
        let extracted = validate_harm_response(prose_then_fence, &["F1".to_owned()]).unwrap();
        assert_eq!(extracted.len(), 1);
        assert_eq!(extracted[0].harm, "limited");
    }

    #[test]
    fn response_validation_enforces_keys_enums_and_coverage_independently() {
        let keys = vec!["F1".to_owned(), "F2".to_owned()];
        let valid = json!({
            "findings": [
                {
                    "key": "F1", "holds": "yes", "cause": "change", "intent": "none",
                    "quote": "", "source": "", "hand_off": "fix", "why": "traced"
                },
                {
                    "key": "F2", "holds": "no", "cause": "before", "intent": "stated",
                    "quote": "meant", "source": "src/lib.rs:1", "hand_off": "drop", "why": "traced"
                }
            ]
        })
        .to_string();
        let parsed = validate_check_response(&valid, &keys, false).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed["F1"].holds, "yes");
        assert_eq!(parsed["F2"].cause, "before");

        let missing = json!({
            "findings": [{
                "key": "F1", "holds": "yes", "cause": "change", "intent": "none",
                "quote": "", "source": "", "hand_off": "fix", "why": "traced"
            }]
        })
        .to_string();
        assert!(validate_check_response(&missing, &keys, false).unwrap_err().contains("F2"));

        let dup = json!({
            "findings": [
                {"key": "F1", "holds": "yes", "cause": "change", "intent": "none", "quote": "", "source": "", "hand_off": "fix", "why": ""},
                {"key": "F1", "holds": "yes", "cause": "change", "intent": "none", "quote": "", "source": "", "hand_off": "fix", "why": ""}
            ]
        })
        .to_string();
        assert!(validate_check_response(&dup, &keys, false).unwrap_err().contains("duplicate"));

        let bad_enum = json!({
            "findings": [
                {"key": "F1", "holds": "maybe", "cause": "change", "intent": "none", "quote": "", "source": "", "hand_off": "fix", "why": ""},
                {"key": "F2", "holds": "no", "cause": "before", "intent": "none", "quote": "", "source": "", "hand_off": "drop", "why": ""}
            ]
        })
        .to_string();
        assert!(validate_check_response(&bad_enum, &keys, false).unwrap_err().contains("holds"));

        let valid_harm = json!({
            "findings": [
                {"key": "F1", "harm": "serious", "reach": "ordinary", "because": "Leaks token."},
                {"key": "F2", "harm": "limited", "reach": "unusual", "because": "Message typo."}
            ]
        })
        .to_string();
        let harms = validate_harm_response(&valid_harm, &keys).unwrap();
        assert_eq!(harms.len(), 2);
        assert_eq!(harms[0].harm, "serious");

        let bad_harm = json!({
            "findings": [
                {"key": "F1", "harm": "unrated", "reach": "ordinary", "because": "x"},
                {"key": "F2", "harm": "limited", "reach": "ordinary", "because": "y"}
            ]
        })
        .to_string();
        assert!(validate_harm_response(&bad_harm, &keys).unwrap_err().contains("harm"));

        // Strict schema validation: missing hand_off, extra top-level/item keys,
        // wrong-case or whitespace-padded keys/enums are all rejected.
        let missing_hand_off = json!({
            "findings": [
                {"key": "F1", "holds": "yes", "cause": "change", "intent": "none", "quote": "", "source": "", "why": ""},
                {"key": "F2", "holds": "no", "cause": "before", "intent": "none", "quote": "", "source": "", "hand_off": "drop", "why": ""}
            ]
        })
        .to_string();
        assert!(
            validate_check_response(&missing_hand_off, &keys, false)
                .unwrap_err()
                .contains("hand_off")
        );

        let extra_top = json!({
            "extra": true,
            "findings": [
                {"key": "F1", "holds": "yes", "cause": "change", "intent": "none", "quote": "", "source": "", "hand_off": "fix", "why": ""},
                {"key": "F2", "holds": "no", "cause": "before", "intent": "none", "quote": "", "source": "", "hand_off": "drop", "why": ""}
            ]
        })
        .to_string();
        assert!(validate_check_response(&extra_top, &keys, false).unwrap_err().contains("extra"));

        let extra_item = json!({
            "findings": [
                {"key": "F1", "holds": "yes", "cause": "change", "intent": "none", "quote": "", "source": "", "hand_off": "fix", "why": "", "sneaky": 1},
                {"key": "F2", "holds": "no", "cause": "before", "intent": "none", "quote": "", "source": "", "hand_off": "drop", "why": ""}
            ]
        })
        .to_string();
        assert!(validate_check_response(&extra_item, &keys, false).unwrap_err().contains("sneaky"));

        let lowercase_key = json!({
            "findings": [
                {"key": "f1", "holds": "yes", "cause": "change", "intent": "none", "quote": "", "source": "", "hand_off": "fix", "why": ""},
                {"key": "F2", "holds": "no", "cause": "before", "intent": "none", "quote": "", "source": "", "hand_off": "drop", "why": ""}
            ]
        })
        .to_string();
        assert!(validate_check_response(&lowercase_key, &keys, false).is_err());

        let padded_enum = json!({
            "findings": [
                {"key": "F1", "holds": " yes ", "cause": "change", "intent": "none", "quote": "", "source": "", "hand_off": "fix", "why": ""},
                {"key": "F2", "holds": "no", "cause": "before", "intent": "none", "quote": "", "source": "", "hand_off": "drop", "why": ""}
            ]
        })
        .to_string();
        assert!(validate_check_response(&padded_enum, &keys, false).is_err());

        let extra_harm = json!({
            "findings": [
                {"key": "F1", "harm": "serious", "reach": "ordinary", "because": "x", "extra": 1},
                {"key": "F2", "harm": "limited", "reach": "ordinary", "because": "y"}
            ]
        })
        .to_string();
        assert!(validate_harm_response(&extra_harm, &keys).unwrap_err().contains("extra"));

        let padded_harm = json!({
            "findings": [
                {"key": " F1 ", "harm": "serious", "reach": "ordinary", "because": "x"},
                {"key": "F2", "harm": "limited", "reach": "ordinary", "because": "y"}
            ]
        })
        .to_string();
        assert!(validate_harm_response(&padded_harm, &keys).is_err());

        // Standing response validation.
        let valid_standing = json!({
            "findings": [
                {"key": "F1", "standing": "resolved", "quote": "check()", "source": "src/lib.rs:4", "why": "Fixed."},
                {"key": "F2", "standing": "still_present", "quote": "", "source": "", "why": "Still broken."}
            ]
        })
        .to_string();
        let standings = validate_standing_response(&valid_standing, &keys).unwrap();
        assert_eq!(standings.len(), 2);
        assert_eq!(standings[0].standing, "resolved");

        let extra_standing = json!({
            "findings": [
                {"key": "F1", "standing": "resolved", "quote": "", "source": "", "why": "", "bonus": 1},
                {"key": "F2", "standing": "cannot_tell", "quote": "", "source": "", "why": ""}
            ]
        })
        .to_string();
        assert!(validate_standing_response(&extra_standing, &keys).unwrap_err().contains("bonus"));

        // F16: array-wrapped JSON verdicts (raw or fenced) must be rejected rather than unwrapped.
        let array_wrapped_standing = format!("[{valid_standing}]");
        assert!(validate_standing_response(&array_wrapped_standing, &keys).is_err());
        let fenced_array = format!("```json\n[{valid_standing}]\n```");
        assert!(validate_standing_response(&fenced_array, &keys).is_err());

        // F9: an unrelated fenced scalar (e.g. a preliminary count) before a
        // valid prose verdict must not suppress the verdict.
        let fenced_scalar_then_verdict =
            format!("Preliminary count:\n```json\n1\n```\nFinal verdict: {valid_harm}");
        let recovered = validate_harm_response(&fenced_scalar_then_verdict, &keys).unwrap();
        assert_eq!(recovered.len(), 2);
        assert_eq!(recovered[0].harm, "serious");

        // F1: a fence containing explanatory text before a valid JSON object recovers the object.
        let prose_inside_fence = format!("```json\nFinal verdict:\n{valid_harm}\n```");
        assert_eq!(validate_harm_response(&prose_inside_fence, &keys).unwrap().len(), 2);

        // F4: a fenced JSON verdict whose string value quotes triple backticks recovers cleanly.
        let backticks_in_json = format!(
            "```json\n{}\n```",
            json!({
                "findings": [
                    {"key": "F1", "harm": "limited", "reach": "ordinary", "because": "The closing ``` is missing."},
                    {"key": "F2", "harm": "limited", "reach": "ordinary", "because": "Minor."}
                ]
            })
        );
        assert_eq!(validate_harm_response(&backticks_in_json, &keys).unwrap().len(), 2);

        // F12: prose preceding an unfenced array-wrapped verdict must still be
        // rejected, while an unrelated prose bracket or array before a valid
        // object must still succeed.
        let prose_array = format!("Result follows: [{valid_standing}]");
        assert!(validate_standing_response(&prose_array, &keys).is_err());
        let prose_after_array = format!("Note [1] (see [docs]): {valid_harm}");
        assert_eq!(validate_harm_response(&prose_after_array, &keys).unwrap().len(), 2);
        let array_wrapped_check = format!("[{valid}]");
        assert!(validate_check_response(&array_wrapped_check, &keys, false).is_err());
        let array_wrapped_harm = format!("[{valid_harm}]");
        assert!(validate_harm_response(&array_wrapped_harm, &keys).is_err());
    }

    #[test]
    fn snapshot_tools_enforce_traversal_symlink_regex_unicode_binary_literal_and_size_guards() {
        let (dir, base) = test_repo();
        // Add non-ASCII filename, literal-pathspec brackets, regex target, late-NUL binary, and oversized base file.
        std::fs::write(dir.path().join("café.rs"), "fn  run() {}\n").unwrap();
        std::fs::write(dir.path().join("a[1].rs"), "const BRACKET: u8 = 1;\n").unwrap();
        std::fs::write(dir.path().join("a1.rs"), "const PLAIN: u8 = 1;\n").unwrap();
        let huge = vec![b'x'; (MAX_FILE_READ_BYTES as usize) + 64];
        std::fs::write(dir.path().join("huge.txt"), &huge).unwrap();
        sh(dir.path(), "git add café.rs 'a[1].rs' a1.rs huge.txt && git commit -q -m extras");
        let base2 = git_out(dir.path(), &["rev-parse", "HEAD"]);
        // Modify both a[1].rs and a1.rs in head.
        std::fs::write(dir.path().join("a[1].rs"), "const BRACKET: u8 = 2;\n").unwrap();
        std::fs::write(dir.path().join("a1.rs"), "const PLAIN: u8 = 2;\n").unwrap();
        // Late NUL byte past 8192 bytes (tracked in git).
        let mut late_nul = vec![b'a'; 8192];
        late_nul.extend_from_slice(b"\n\0\nmarker=secret_late_nul\n");
        std::fs::write(dir.path().join("late_nul.bin"), &late_nul).unwrap();
        sh(dir.path(), "git add late_nul.bin");

        // Clean-filtered file (.gitattributes) and untracked/gitignored secrets.
        std::fs::write(dir.path().join(".gitattributes"), "secret.env filter=redact\n").unwrap();
        std::fs::write(dir.path().join("secret.env"), "RAW_CLEAN_FILTER_SECRET=do_not_expose\n")
            .unwrap();
        std::fs::write(dir.path().join(".gitignore"), "generated.rs\nignored.env\n").unwrap();
        std::fs::write(dir.path().join("ignored.env"), "IGNORED_SECRET=hidden\n").unwrap();
        std::fs::write(dir.path().join("untracked.txt"), "UNTRACKED_SECRET=hidden\n").unwrap();
        sh(dir.path(), "git add .gitattributes secret.env .gitignore");

        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "TOP_SECRET_PAYLOAD_999").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                outside.path().join("secret.txt"),
                dir.path().join("escape_link.txt"),
            )
            .unwrap();
            std::os::unix::fs::symlink(
                dir.path().join(".git/HEAD"),
                dir.path().join("git_link.txt"),
            )
            .unwrap();
        }
        let tools =
            LocalSnapshotTools::new(dir.path(), &base2, Some(&base), Path::new("git")).unwrap();

        // Legitimate reads from head/, base/, and reviewed/ succeed.
        let head_read = tools.read_file(SnapshotSide::Head, "src/lib.rs", 1, Some(5)).unwrap();
        assert!(head_read.contains("line three"), "{head_read}");
        let rev_read = tools.read_file(SnapshotSide::Reviewed, "src/lib.rs", 1, Some(5)).unwrap();
        assert!(rev_read.contains("line 3"), "{rev_read}");
        assert!(!rev_read.contains("line three"), "{rev_read}");

        // F16: base read_file enforces MAX_FILE_READ_BYTES before loading blob, and
        // F6: directory passed to base read_file is rejected non-recursively.
        let huge_err = tools.read_file(SnapshotSide::Base, "huge.txt", 1, Some(5)).unwrap_err();
        assert!(huge_err.contains("exceeds maximum readable size"), "{huge_err}");
        let dir_err = tools.read_file(SnapshotSide::Base, "src", 1, Some(5)).unwrap_err();
        assert!(dir_err.contains("not a regular file"), "{dir_err}");

        // F7/F13: grep_code on oversized file reports skipped files rather than definitive absence.
        let huge_grep = tools.grep_code(SnapshotSide::Base, "x", "huge.txt", 10).unwrap();
        assert!(huge_grep.contains("skipped 1 file(s)"), "{huge_grep}");

        // F2: force-tracked ignored files remain visible in head list_files and grep_code.
        std::fs::write(dir.path().join("generated.rs"), "const FORCED_TRACKED: u8 = 7;\n").unwrap();
        sh(dir.path(), "git add -f generated.rs");
        let forced_list = tools.list_files(SnapshotSide::Head, "", Some("generated"), 20).unwrap();
        assert!(forced_list.contains("generated.rs"), "{forced_list}");
        let forced_grep = tools.grep_code(SnapshotSide::Head, "FORCED_TRACKED", "", 20).unwrap();
        assert!(forced_grep.contains("generated.rs:1:"), "{forced_grep}");

        // F27 & F1: clean-filtered files are never exposed from head/ (read, grep, or diff),
        // and untracked/ignored files are blocked.
        let filtered_read =
            tools.read_file(SnapshotSide::Head, "secret.env", 1, Some(10)).unwrap_err();
        assert!(filtered_read.contains("clean filter"), "{filtered_read}");
        assert!(!filtered_read.contains("RAW_CLEAN_FILTER_SECRET"), "{filtered_read}");
        let filtered_diff = tools.diff_file("secret.env", SnapshotSide::Base).unwrap_err();
        assert!(filtered_diff.contains("clean filter"), "{filtered_diff}");
        assert!(!filtered_diff.contains("RAW_CLEAN_FILTER_SECRET"), "{filtered_diff}");
        assert!(tools.is_clean_filtered("secret.env"));
        assert!(!tools.is_clean_filtered("src/lib.rs"));
        let filtered_grep =
            tools.grep_code(SnapshotSide::Head, "RAW_CLEAN_FILTER_SECRET", "", 20).unwrap();
        assert!(filtered_grep.contains("skipped 1 clean-filtered file(s)"), "{filtered_grep}");
        assert!(!filtered_grep.contains("do_not_expose"), "{filtered_grep}");

        // F2 & F10: tracked symlinks pointing to untracked or clean-filtered in-tree targets
        // must not bypass tracked-only or clean-filter guards on read, grep, or diff.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                dir.path().join("ignored.env"),
                dir.path().join("tracked_link_to_ignored.env"),
            )
            .unwrap();
            std::os::unix::fs::symlink(
                dir.path().join("secret.env"),
                dir.path().join("tracked_link_to_filtered.env"),
            )
            .unwrap();
            sh(dir.path(), "git add tracked_link_to_ignored.env tracked_link_to_filtered.env");
            let link_ign_err = tools
                .read_file(SnapshotSide::Head, "tracked_link_to_ignored.env", 1, Some(10))
                .unwrap_err();
            assert!(link_ign_err.contains("not tracked"), "{link_ign_err}");
            assert!(!link_ign_err.contains("IGNORED_SECRET"), "{link_ign_err}");

            let link_flt_err = tools
                .read_file(SnapshotSide::Head, "tracked_link_to_filtered.env", 1, Some(10))
                .unwrap_err();
            assert!(link_flt_err.contains("clean filter"), "{link_flt_err}");
            assert!(!link_flt_err.contains("RAW_CLEAN_FILTER_SECRET"), "{link_flt_err}");

            let link_diff_err =
                tools.diff_file("tracked_link_to_filtered.env", SnapshotSide::Base).unwrap_err();
            assert!(link_diff_err.contains("clean-filtered"), "{link_diff_err}");

            let link_grep = tools.grep_code(SnapshotSide::Head, "IGNORED_SECRET", "", 20).unwrap();
            assert!(link_grep.starts_with("No matches"), "{link_grep}");
            assert!(!link_grep.contains("hidden"), "{link_grep}");

            // F2/F6: tracked symlink pointing to an in-tree directory still yields its own diff,
            // while a plain directory is rejected by diff_file.
            std::fs::create_dir_all(dir.path().join("releases/v1")).unwrap();
            std::fs::create_dir_all(dir.path().join("releases/v2")).unwrap();
            std::fs::write(dir.path().join("releases/v1/tag"), "v1\n").unwrap();
            std::fs::write(dir.path().join("releases/v2/tag"), "v2\n").unwrap();
            std::os::unix::fs::symlink("releases/v1", dir.path().join("current_dir_link")).unwrap();
            sh(dir.path(), "git add releases current_dir_link && git commit -q -m dir-link");
            let base3 = git_out(dir.path(), &["rev-parse", "HEAD"]);
            std::fs::remove_file(dir.path().join("current_dir_link")).unwrap();
            std::os::unix::fs::symlink("releases/v2", dir.path().join("current_dir_link")).unwrap();
            let tools3 =
                LocalSnapshotTools::new(dir.path(), &base3, None, Path::new("git")).unwrap();
            let sym_diff = tools3.diff_file("current_dir_link", SnapshotSide::Base).unwrap();
            assert!(
                sym_diff.contains("releases/v1") && sym_diff.contains("releases/v2"),
                "{sym_diff}"
            );
            let plain_dir_err = tools3.diff_file("releases", SnapshotSide::Base).unwrap_err();
            assert!(plain_dir_err.contains("is a directory"), "{plain_dir_err}");

            // F19/F23: a directory deleted from the working tree is still rejected as a directory in diff_file.
            std::fs::remove_dir_all(dir.path().join("releases")).unwrap();
            let deleted_dir_err = tools3.diff_file("releases", SnapshotSide::Base).unwrap_err();
            assert!(deleted_dir_err.contains("is a directory"), "{deleted_dir_err}");
        }

        for hidden in ["ignored.env", "untracked.txt"] {
            let err = tools.read_file(SnapshotSide::Head, hidden, 1, Some(10)).unwrap_err();
            assert!(err.contains("not tracked"), "expected rejection for {hidden}: {err}");
        }
        // F13: head list_files hides untracked, gitignored, clean-filtered files, and symlinks to them.
        let head_list = tools.list_files(SnapshotSide::Head, "", None, 100).unwrap();
        assert!(!head_list.lines().any(|l| l == "ignored.env"), "{head_list}");
        assert!(!head_list.lines().any(|l| l == "untracked.txt"), "{head_list}");
        assert!(!head_list.lines().any(|l| l == "secret.env"), "{head_list}");
        assert!(!head_list.lines().any(|l| l == "tracked_link_to_filtered.env"), "{head_list}");
        assert!(!head_list.lines().any(|l| l == "tracked_link_to_ignored.env"), "{head_list}");
        let hidden_grep = tools.grep_code(SnapshotSide::Head, "SECRET=hidden", "", 20).unwrap();
        assert!(hidden_grep.starts_with("No matches"), "{hidden_grep}");

        // F17: non-ASCII filenames in base list_files are unquoted and match filters.
        let base_list = tools.list_files(SnapshotSide::Base, "", Some("café"), 50).unwrap();
        assert!(base_list.contains("café.rs"), "{base_list}");

        // F8/F18: regex search behaves identically on base and head (`fn\s+run`).
        let base_grep = tools.grep_code(SnapshotSide::Base, r"fn\s+run", "", 20).unwrap();
        let head_grep = tools.grep_code(SnapshotSide::Head, r"fn\s+run", "", 20).unwrap();
        assert!(base_grep.contains("café.rs:1:fn  run() {}"), "{base_grep}");
        assert!(head_grep.contains("café.rs:1:fn  run() {}"), "{head_grep}");

        // F19: head grep skips files with a NUL byte past offset 8192 (consistent with read_file).
        let bin_grep = tools.grep_code(SnapshotSide::Head, "secret_late_nul", "", 20).unwrap();
        assert!(bin_grep.starts_with("No matches"), "{bin_grep}");
        assert!(!bin_grep.contains("marker=secret_late_nul"), "{bin_grep}");

        // F20: diff_file uses literal pathspecs so `a[1].rs` never returns `a1.rs`.
        let bracket_diff = tools.diff_file("a[1].rs", SnapshotSide::Base).unwrap();
        assert!(bracket_diff.contains("BRACKET"), "{bracket_diff}");
        assert!(!bracket_diff.contains("PLAIN"), "{bracket_diff}");

        // Path traversal, absolute paths, backslashes, and .git are blocked.
        for bad in [
            "../secret.txt",
            "head/../../etc/passwd",
            "/etc/passwd",
            ".git/HEAD",
            ".GIT/config",
            "src\\lib.rs",
        ] {
            let err = tools.execute("read_file", &json!({ "path": bad }));
            assert!(err.starts_with("Error:"), "expected rejection for {bad}: {err}");
        }

        // Symlinks escaping snapshot root or targeting .git are blocked.
        #[cfg(unix)]
        {
            let err = tools.execute("read_file", &json!({ "path": "head/escape_link.txt" }));
            assert!(err.contains("Access denied"), "{err}");
            assert!(!err.contains("TOP_SECRET_PAYLOAD_999"), "{err}");

            let err = tools.execute("read_file", &json!({ "path": "head/git_link.txt" }));
            assert!(err.contains("Access denied"), "{err}");

            let grep_out = tools.execute("grep_code", &json!({ "pattern": "TOP_SECRET" }));
            assert!(grep_out.starts_with("No matches"), "{grep_out}");
            assert!(!grep_out.contains("TOP_SECRET_PAYLOAD_999"), "{grep_out}");

            let listed = tools.execute("list_files", &json!({ "side": "head" }));
            assert!(!listed.contains("escape_link.txt"), "{listed}");
            assert!(!listed.contains("git_link.txt"), "{listed}");
        }
    }

    #[test]
    fn truncate_chars_and_redaction_never_exceed_budget_or_leak_keys() {
        // F21: truncate_chars never exceeds max_chars, including its marker.
        for max in [0, 5, 16, 17, 40, CHECK_PER_CALL_OUTPUT_CHARS] {
            let big = "a".repeat(max + 500);
            let out = truncate_chars(&big, max);
            assert!(out.chars().count() <= max, "len {} exceeded max {max}", out.chars().count());
        }

        // F13: redaction catches keys straddling 240-char boundary and JSON \u002d escapes.
        let key = "test-private-key-99";
        let client = LocalOmlxClient::new(
            "http://127.0.0.1:8989",
            "Qwen4-35B-A3B-8bit".to_owned(),
            Some(key.to_owned()),
        )
        .unwrap();
        let straddle = format!("{}{key}", "x".repeat(235));
        let red_straddle = truncate_chars(&client.redact(&straddle), 240);
        assert!(!red_straddle.contains("test-"), "{red_straddle}");
        let escaped = r#"{"error":"test\u002dprivate\u002dkey-99"}"#;
        let red_escaped = client.redact(escaped);
        assert!(!red_escaped.contains("private"), "{red_escaped}");
        assert!(red_escaped.contains("[REDACTED]"), "{red_escaped}");
    }

    #[test]
    fn client_refuses_redirects_redacts_200_errors_and_appends_synthesis_user_message() {
        // 1. 302 redirect is refused on preflight.
        let (redir_url, _) = start_fake_server(vec![(302, "{}".to_owned())]);
        let redir_client =
            LocalOmlxClient::new(&redir_url, "Qwen4-35B-A3B-8bit".to_owned(), None).unwrap();
        let err = redir_client.preflight().unwrap_err();
        assert!(err.contains("302") && err.contains("redirect"), "{err}");

        // 2. F15 & F20: 200 status payload echoing the bearer key in `error` (even
        // straddling the 120-char truncation boundary) is redacted BEFORE truncating.
        let secret_key = "DEMO-1234567890-ABCDEFGHIJ";
        let straddling_error = format!("{}{secret_key}", "x".repeat(100));
        let (leak_url, _) = start_fake_server(vec![(
            200,
            json!({
                "models": [{
                    "id": "Qwen4-35B-A3B-8bit",
                    "error": straddling_error,
                }]
            })
            .to_string(),
        )]);
        let leak_client = LocalOmlxClient::new(
            &leak_url,
            "Qwen4-35B-A3B-8bit".to_owned(),
            Some(secret_key.to_owned()),
        )
        .unwrap();
        let leak_err = leak_client.preflight().unwrap_err();
        assert!(!leak_err.contains("DEMO"), "key prefix leaked after truncation: {leak_err}");
        assert!(!leak_err.contains(secret_key), "{leak_err}");
        assert!(leak_err.contains("[REDACTED]"), "{leak_err}");

        // 2b. F10: successful standing/check/harm answers echoing the bearer key are redacted.
        let (echo_url, _) = start_fake_server(vec![
            (
                200,
                json!({
                    "choices": [{ "message": { "role": "assistant", "content": "Checked." } }]
                })
                .to_string(),
            ),
            (
                200,
                json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": json!({
                                "findings": [{
                                    "key": "F1",
                                    "standing": "still_present",
                                    "quote": "",
                                    "source": "",
                                    "why": format!("Request used {secret_key}")
                                }]
                            }).to_string()
                        }
                    }]
                })
                .to_string(),
            ),
        ]);
        let (dir_echo, base_echo) = test_repo();
        let tools_echo =
            LocalSnapshotTools::new(dir_echo.path(), &base_echo, None, Path::new("git")).unwrap();
        let echo_client = LocalOmlxClient::new(
            &echo_url,
            "Qwen4-35B-A3B-8bit".to_owned(),
            Some(secret_key.to_owned()),
        )
        .unwrap();
        let standing_out = echo_client
            .run_standing_batch(&tools_echo, "Check standing", &["F1".to_owned()], None)
            .unwrap();
        assert!(!standing_out[0].why.contains(secret_key), "{:?}", standing_out[0].why);
        assert!(standing_out[0].why.contains("[REDACTED]"), "{:?}", standing_out[0].why);

        // F16: redacting a bearer key inside decoded review evidence must NOT
        // decode unrelated `\uXXXX` source escapes elsewhere in the same string.
        let preserved = echo_client
            .redact(r#"label = "\u0041"; token = "DEMO-1234567890-ABCDEFGHIJ"; path = "a\/b""#);
        assert_eq!(preserved, r#"label = "\u0041"; token = "[REDACTED]"; path = "a\/b""#);
        // Escaped form of the key itself is still caught without touching unrelated escapes.
        let escaped_key_client =
            LocalOmlxClient::new(&echo_url, "Qwen4".to_owned(), Some("test-key".to_owned()))
                .unwrap();
        assert_eq!(
            escaped_key_client.redact(r#"keep = "\u0041"; leak = "test\u002dkey""#),
            r#"keep = "\u0041"; leak = "[REDACTED]""#
        );

        // F14: keys containing supplementary Unicode characters (encoded as JSON
        // UTF-16 surrogate pairs) are redacted without mutating unrelated escapes.
        let emoji_client =
            LocalOmlxClient::new(&echo_url, "Qwen4".to_owned(), Some("demo🔑key".to_owned()))
                .unwrap();
        assert_eq!(
            emoji_client.redact(r#"{"keep":"\u0041","error":"bad demo\uD83D\uDD11key"}"#),
            r#"{"keep":"\u0041","error":"bad [REDACTED]"}"#
        );

        // F15: keys containing quotes or backslashes (JSON-escaped in HTTP error
        // bodies as `\"` or `\\`) are redacted while leaving surrounding quotes intact.
        let quoted_client =
            LocalOmlxClient::new(&echo_url, "Qwen4".to_owned(), Some("demo\"key".to_owned()))
                .unwrap();
        assert_eq!(
            quoted_client.redact(r#"{"keep":"\"ok\"","error":"demo\"key"}"#),
            r#"{"keep":"\"ok\"","error":"[REDACTED]"}"#
        );
        let slash_client =
            LocalOmlxClient::new(&echo_url, "Qwen4".to_owned(), Some(r#"demo\key"#.to_owned()))
                .unwrap();
        assert_eq!(slash_client.redact(r#"{"error":"demo\\key"}"#), r#"{"error":"[REDACTED]"}"#);

        // F11: doubly and triply escaped keys inside JSON-serialized upstream
        // diagnostics are redacted while preserving unrelated escapes.
        let nested_client =
            LocalOmlxClient::new(&echo_url, "Qwen4".to_owned(), Some("demo-key".to_owned()))
                .unwrap();
        assert_eq!(
            nested_client
                .redact(r#"{"detail":"upstream returned {\"token\":\"demo\\u002dkey\"}"}"#),
            r#"{"detail":"upstream returned {\"token\":\"[REDACTED]\"}"}"#
        );
        assert_eq!(
            nested_client.redact(r#"{"detail":"triple demo\\\\u002dkey and keep \\u0041"}"#),
            r#"{"detail":"triple [REDACTED] and keep \\u0041"}"#
        );
        assert_eq!(
            emoji_client.redact(r#"{"detail":"nested demo\\uD83D\\uDD11key"}"#),
            r#"{"detail":"nested [REDACTED]"}"#
        );
        assert_eq!(
            quoted_client.redact(r#"{"detail":"nested demo\\\"key"}"#),
            r#"{"detail":"nested [REDACTED]"}"#
        );
        // F7: deeper nested JSON escape layers (e.g. 4 layers: eight backslashes)
        // are decoded until fixpoint up to the cap while keeping unrelated escapes.
        assert_eq!(
            nested_client.redact(r#"{"detail":"quad demo\\\\\\\\u002dkey and keep \\u0041"}"#),
            r#"{"detail":"quad [REDACTED] and keep \\u0041"}"#
        );

        // F11/F12: HTTP 401/3xx/5xx error messages redact any bearer key that
        // matches a substring of the request URL (e.g. path or port).
        let (unauth_url, _) = start_fake_server(vec![
            (401, String::new()),
            (401, String::new()),
            (302, String::new()),
        ]);
        let path_key_client =
            LocalOmlxClient::new(&unauth_url, "Qwen4".to_owned(), Some("models/status".to_owned()))
                .unwrap();
        let err_401_path = path_key_client.preflight().unwrap_err();
        assert!(
            !err_401_path.contains("models/status"),
            "401 leaked URL-substring key: {err_401_path}"
        );
        assert!(err_401_path.contains("[REDACTED]"), "{err_401_path}");

        let port_key = unauth_url.rsplit(':').next().unwrap().to_owned();
        let port_key_client =
            LocalOmlxClient::new(&unauth_url, "Qwen4".to_owned(), Some(port_key.clone())).unwrap();
        let err_401_port = port_key_client.preflight().unwrap_err();
        assert!(!err_401_port.contains(&port_key), "401 leaked port key: {err_401_port}");
        assert!(err_401_port.contains("[REDACTED]"), "{err_401_port}");

        let err_302_port = port_key_client.preflight().unwrap_err();
        assert!(!err_302_port.contains(&port_key), "302 leaked port key: {err_302_port}");
        assert!(err_302_port.contains("[REDACTED]"), "{err_302_port}");

        // F1/F4: overlapping active + secondary secrets must be redacted in a
        // single merged pass so the shorter prefix never leaves the longer tail.
        let overlap_client =
            LocalOmlxClient::new(&unauth_url, "Qwen4".to_owned(), Some("demo-key".to_owned()))
                .unwrap()
                .with_extra_redaction_keys(vec!["demo-key-archive-42".to_owned()]);
        assert_eq!(
            overlap_client.redact("model=demo-key-archive-42 other=demo-key"),
            "model=[REDACTED] other=[REDACTED]"
        );
        // Debug formatting must never expose active or extra redaction keys.
        let dbg = format!("{overlap_client:?}");
        assert!(
            !dbg.contains("demo-key") && !dbg.contains("archive-42") && dbg.contains("[REDACTED]"),
            "Debug output leaked credentials: {dbg}"
        );

        // F3/F5: secondary credentials registered on the client are redacted
        // BEFORE HTTP 500 (240-char) and model-status (120-char) truncation.
        let pad_220 = "x".repeat(220);
        let pad_100 = "y".repeat(100);
        let (trunc_url, _) = start_fake_server(vec![
            (500, format!("{pad_220}archive-token-1234{}", "z".repeat(30))),
            (
                200,
                json!({
                    "models": [{
                        "id": "Qwen4",
                        "status": "error",
                        "error": format!("{pad_100}archive-token-1234{}", "z".repeat(30))
                    }]
                })
                .to_string(),
            ),
        ]);
        let trunc_client =
            LocalOmlxClient::new(&trunc_url, "Qwen4".to_owned(), Some("active-A".to_owned()))
                .unwrap()
                .with_extra_redaction_keys(vec!["archive-token-1234".to_owned()]);
        let err_500_trunc = trunc_client.preflight().unwrap_err();
        assert!(
            !err_500_trunc.contains("arch") && err_500_trunc.contains("[RED"),
            "secondary key prefix leaked across 240-char HTTP error truncation: {err_500_trunc}"
        );
        let err_status_trunc = trunc_client.preflight().unwrap_err();
        assert!(
            !err_status_trunc.contains("arch") && err_status_trunc.contains("[RED"),
            "secondary key prefix leaked across 120-char model error truncation: {err_status_trunc}"
        );

        // 3. Multi-turn Stage::Check: tool call turn -> tool result -> explicit user synthesis turn -> fixed-key JSON.
        let (dir, base) = test_repo();
        let tools = LocalSnapshotTools::new(dir.path(), &base, None, Path::new("git")).unwrap();
        let turn1 = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "read_file",
                            "arguments": "{\"path\":\"base/src/lib.rs\",\"start_line\":18,\"end_line\":22}"
                        }
                    }]
                }
            }]
        })
        .to_string();
        let turn2 = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Done inspecting."
                }
            }]
        })
        .to_string();
        let final_turn = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "{\"findings\":[{\"key\":\"F1\",\"holds\":\"yes\",\"cause\":\"change\",\"intent\":\"none\",\"quote\":\"\",\"source\":\"\",\"hand_off\":\"fix\",\"why\":\"Base had line 20, head changed it.\"}]}"
                }
            }]
        })
        .to_string();

        let (url, recorded) =
            start_fake_server(vec![(200, turn1), (200, turn2), (200, final_turn)]);
        let client = LocalOmlxClient::new(&url, "Qwen4-35B-A3B-8bit".to_owned(), None).unwrap();
        let result =
            client.run_check_batch(&tools, "Check F1", &["F1".to_owned()], false, None).unwrap();
        assert_eq!(result["F1"].holds, "yes");
        assert_eq!(result["F1"].cause, "change");

        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[0].1["reasoning_effort"], "low");
        assert_eq!(reqs[0].1["thinking_budget"], CHECK_TOOL_THINKING_BUDGET);
        assert!(reqs[0].1["tools"].is_array());
        let t2_msgs = reqs[1].1["messages"].as_array().unwrap();
        assert_eq!(t2_msgs.last().unwrap()["role"], "tool");
        assert!(t2_msgs.last().unwrap()["content"].as_str().unwrap().contains("line 20"));
        let final_req = &reqs[2].1;
        let final_msgs = final_req["messages"].as_array().unwrap();
        assert_eq!(final_msgs.last().unwrap()["role"], "user");
        assert!(final_msgs.last().unwrap()["content"].as_str().unwrap().contains("F1"));
        assert_eq!(final_req["thinking_budget"], CHECK_FINAL_THINKING_BUDGET);
        assert_eq!(final_req["reasoning_effort"], "low");
        assert_eq!(
            final_req["response_format"]["json_schema"]["schema"]["properties"]["findings"]["minItems"],
            1
        );
        assert_eq!(
            final_req["response_format"]["json_schema"]["schema"]["properties"]["findings"]["items"]
                ["properties"]["key"]["enum"],
            json!(["F1"])
        );
        assert!(final_req.get("tools").is_none());

        // 4. F21: Even when turn 0 emits no tool_calls and valid JSON, run_check_batch
        // still performs the schema-constrained synthesis turn with CHECK_FINAL_THINKING_BUDGET.
        let turn0_json = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "{\"findings\":[{\"key\":\"F1\",\"holds\":\"yes\",\"cause\":\"change\",\"intent\":\"none\",\"quote\":\"\",\"source\":\"\",\"hand_off\":\"fix\",\"why\":\"Draft answer without schema.\"}]}"
                }
            }]
        })
        .to_string();
        let synth_json = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "{\"findings\":[{\"key\":\"F1\",\"holds\":\"yes\",\"cause\":\"change\",\"intent\":\"none\",\"quote\":\"\",\"source\":\"\",\"hand_off\":\"fix\",\"why\":\"Schema-constrained final answer.\"}]}"
                }
            }]
        })
        .to_string();
        let (no_tool_url, no_tool_reqs) =
            start_fake_server(vec![(200, turn0_json), (200, synth_json)]);
        let no_tool_client =
            LocalOmlxClient::new(&no_tool_url, "Qwen4-35B-A3B-8bit".to_owned(), None).unwrap();
        let no_tool_res = no_tool_client
            .run_check_batch(&tools, "Check F1", &["F1".to_owned()], false, None)
            .unwrap();
        assert_eq!(no_tool_res["F1"].why, "Schema-constrained final answer.");
        let reqs = no_tool_reqs.lock().unwrap();
        assert_eq!(reqs.len(), 2, "must not short-circuit turn 0 without synthesis turn");
        assert_eq!(reqs[1].1["thinking_budget"], CHECK_FINAL_THINKING_BUDGET);
        assert_eq!(reqs[1].1["response_format"]["json_schema"]["name"], "change_review_check");
        assert!(reqs[1].1.get("tools").is_none());

        // 5. F22: Stage::Harm explicitly sets thinking_budget = 0 alongside reasoning_effort = "off".
        let harm_reply = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "{\"findings\":[{\"key\":\"F1\",\"harm\":\"limited\",\"reach\":\"ordinary\",\"because\":\"Minor UI glitch.\"}]}"
                }
            }]
        })
        .to_string();
        let (harm_url, harm_reqs) = start_fake_server(vec![(200, harm_reply)]);
        let harm_client =
            LocalOmlxClient::new(&harm_url, "Qwen4-35B-A3B-8bit".to_owned(), None).unwrap();
        let harms = harm_client.run_harm_batch("Weigh F1", &["F1".to_owned()], None).unwrap();
        assert_eq!(harms.len(), 1);
        let reqs = harm_reqs.lock().unwrap();
        assert_eq!(reqs[0].1["reasoning_effort"], HARM_REASONING_EFFORT);
        assert_eq!(reqs[0].1["thinking_budget"], HARM_THINKING_BUDGET);
        assert_eq!(reqs[0].1["temperature"], HARM_TEMPERATURE);
    }

    #[test]
    fn endpoint_lock_serializes_concurrent_local_requests_across_reviews() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let in_flight_bg = in_flight.clone();
        let max_bg = max_in_flight.clone();

        let server = std::thread::spawn(move || {
            let mut handlers = Vec::new();
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let inf = in_flight_bg.clone();
                let max_inf = max_bg.clone();
                handlers.push(std::thread::spawn(move || {
                    let cur = inf.fetch_add(1, Ordering::SeqCst) + 1;
                    max_inf.fetch_max(cur, Ordering::SeqCst);
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    std::thread::sleep(Duration::from_millis(80));
                    let body = json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "{\"findings\":[{\"key\":\"F1\",\"harm\":\"limited\",\"reach\":\"ordinary\",\"because\":\"Ok.\"}]}"
                            }
                        }]
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                    inf.fetch_sub(1, Ordering::SeqCst);
                }));
            }
            for h in handlers {
                let _ = h.join();
            }
        });

        let lock_dir = tempfile::tempdir().unwrap();
        let c1 = LocalOmlxClient::new(&format!("http://{addr}"), "Qwen4".to_owned(), None)
            .unwrap()
            .with_lock_dir(lock_dir.path().to_path_buf());
        let c2 = LocalOmlxClient::new(&format!("http://{addr}"), "Qwen4".to_owned(), None)
            .unwrap()
            .with_lock_dir(lock_dir.path().to_path_buf());

        let t1 =
            std::thread::spawn(move || c1.run_harm_batch("P1", &["F1".to_owned()], None).unwrap());
        let t2 =
            std::thread::spawn(move || c2.run_harm_batch("P2", &["F1".to_owned()], None).unwrap());
        t1.join().unwrap();
        t2.join().unwrap();
        server.join().unwrap();

        assert_eq!(
            max_in_flight.load(Ordering::SeqCst),
            1,
            "concurrent reviews targeting the same oMLX endpoint must serialize at concurrency = 1"
        );

        // F9: If lock_dir cannot be created (e.g. regular file at lock_dir), fail closed instead of running unlocked.
        let bad_lock_parent = tempfile::tempdir().unwrap();
        let file_as_dir = bad_lock_parent.path().join("not-a-dir");
        std::fs::write(&file_as_dir, "blocking").unwrap();
        let bad_client = LocalOmlxClient::new("http://127.0.0.1:8989", "Qwen4".to_owned(), None)
            .unwrap()
            .with_lock_dir(file_as_dir);
        let lock_err = bad_client.run_harm_batch("P", &["F1".to_owned()], None).unwrap_err();
        assert!(lock_err.contains("lock"), "expected fail-closed lock error: {lock_err}");

        // F5: A review cancelled while queued behind an active lock aborts without running inference.
        let cancel = Arc::new(AtomicBool::new(true));
        let cancelled_client =
            LocalOmlxClient::new("http://127.0.0.1:8989", "Qwen4".to_owned(), None).unwrap();
        let cancel_err = cancelled_client
            .run_harm_batch("P", &["F1".to_owned()], Some(cancel.as_ref()))
            .unwrap_err();
        assert_eq!(cancel_err, "Review cancelled.");

        // F12/F15/F18: equivalent loopback endpoint spellings (including all
        // 127/8 IPv4 loopback addresses and IPv6 loopback) collapse to the same
        // canonical lock key.
        assert_eq!(
            canonical_endpoint_lock_key("http://127.0.0.1"),
            canonical_endpoint_lock_key("http://127.0.0.1:80")
        );
        assert_eq!(
            canonical_endpoint_lock_key("http://localhost:8989"),
            canonical_endpoint_lock_key("http://127.0.0.1:8989")
        );
        assert_eq!(
            canonical_endpoint_lock_key("http://127.0.0.2:8989"),
            canonical_endpoint_lock_key("http://127.0.0.1:8989")
        );
        assert_eq!(
            canonical_endpoint_lock_key("http://[::1]:8989"),
            canonical_endpoint_lock_key("http://127.0.0.1:8989")
        );
        assert_ne!(
            canonical_endpoint_lock_key("http://127.0.0.1:8989"),
            canonical_endpoint_lock_key("http://127.0.0.1:9000")
        );

        // F13: secondary legacy profile lock serializes against a pre-upgrade
        // process holding the old raw-endpoint lock file in `<profile>/locks/`.
        #[cfg(unix)]
        {
            let shared_dir = tempfile::tempdir().unwrap();
            let legacy_dir = tempfile::tempdir().unwrap();
            let ep = "http://127.0.0.1:18989";
            // Simulate a pre-upgrade process holding the old lock file.
            let old_guard =
                acquire_lock_file_at(legacy_dir.path(), &legacy_lock_filename(ep), None).unwrap();
            let cancel_flag = Arc::new(AtomicBool::new(false));
            let cancel_bg = cancel_flag.clone();
            let s_dir = shared_dir.path().to_path_buf();
            let l_dir = legacy_dir.path().to_path_buf();
            let waiter = std::thread::spawn(move || {
                let c = LocalOmlxClient::new(ep, "Qwen4".to_owned(), None)
                    .unwrap()
                    .with_lock_dir(s_dir)
                    .with_legacy_lock_dir(l_dir);
                c.with_endpoint_lock(Some(cancel_bg.as_ref()), || Ok(()))
            });
            std::thread::sleep(Duration::from_millis(40));
            assert!(!waiter.is_finished(), "new client must wait for legacy profile lock");
            drop(old_guard);
            waiter.join().unwrap().unwrap();

            // F8/F13: for `127.0.0.2`, new client also waits on the prior shared
            // filename (`omlx-127_0_0_2_18989.lock`) held by a `20aa81f4` binary.
            let ep_alt = "http://127.0.0.2:18989";
            assert_ne!(prior_shared_lock_filename(ep_alt), canonical_lock_filename(ep_alt));
            assert_eq!(
                prior_shared_lock_filename("http://127.0.0.1:18989"),
                canonical_lock_filename("http://127.0.0.1:18989")
            );
            let prior_guard =
                acquire_lock_file_at(shared_dir.path(), &prior_shared_lock_filename(ep_alt), None)
                    .unwrap();
            let s_dir2 = shared_dir.path().to_path_buf();
            let l_dir2 = legacy_dir.path().to_path_buf();
            let waiter2 = std::thread::spawn(move || {
                let c = LocalOmlxClient::new(ep_alt, "Qwen4".to_owned(), None)
                    .unwrap()
                    .with_lock_dir(s_dir2)
                    .with_legacy_lock_dir(l_dir2);
                c.with_endpoint_lock(None, || Ok(()))
            });
            std::thread::sleep(Duration::from_millis(40));
            assert!(!waiter2.is_finished(), "new client must wait for prior shared 127.0.0.2 lock");
            drop(prior_guard);
            waiter2.join().unwrap().unwrap();
        }
    }

    #[test]
    fn resolve_api_key_checks_config_then_env_then_omlx_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".omlx")).unwrap();
        std::fs::write(
            dir.path().join(".omlx/settings.json"),
            r#"{"auth":{"api_key":"from-file"}}"#,
        )
        .unwrap();
        assert_eq!(
            resolve_api_key(Some("from-cfg"), Some("from-env"), dir.path()).as_deref(),
            Some("from-cfg")
        );
        assert_eq!(
            resolve_api_key(None, Some("from-env"), dir.path()).as_deref(),
            Some("from-env")
        );
        assert_eq!(resolve_api_key(None, None, dir.path()).as_deref(), Some("from-file"));
    }
}
