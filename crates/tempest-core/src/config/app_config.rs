//! `config.json` and `repos.json`.
//!
//! Reading is lenient, as in tempest2: a field with the wrong type is ignored
//! and the rest of the file is kept. Unlike tempest2, top-level keys this
//! version does not know (for example the Remote control server settings) are
//! carried through a load and save untouched, so both versions can share a file.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Serialize;
use serde_json::{Map, Value};

use super::{IssueTracker, Paths, home_dir, read_json, to_pretty_json, write_atomic};
use crate::types::PaneTabKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    Dark,
    Light,
}

/// What happens to terminals and agents when Tempest quits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionsOnQuit {
    Keep,
    Stop,
}

/// How worktrees under each repository are ordered in the sidebar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum WorktreeOrder {
    /// User-defined order via drag and drop.
    #[default]
    Manual,
    /// Most recently created worktree first.
    Created,
    /// Most recently modified worktree first.
    LastModified,
}

impl WorktreeOrder {
    pub const ALL: [WorktreeOrder; 3] = [Self::Created, Self::LastModified, Self::Manual];

    /// As written in `config.json`.
    pub fn key(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Created => "created",
            Self::LastModified => "lastModified",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|order| order.key() == key)
    }

    /// As Settings and the sidebar name it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Manual => "Manual",
            Self::Created => "Creation date",
            Self::LastModified => "Last modified",
        }
    }
}

/// When agents review a change before a pull request (`tempest review`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ChangeReviewMode {
    /// Agents are neither offered the review nor told about it.
    Off,
    /// Agents can run it, and are told to only when the user asks.
    #[default]
    WhenAsked,
    /// Agents are told to run it before every pull request they open.
    Always,
}

impl ChangeReviewMode {
    pub const ALL: [ChangeReviewMode; 3] = [Self::Off, Self::WhenAsked, Self::Always];

    /// As written in `config.json`.
    pub fn key(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::WhenAsked => "whenAsked",
            Self::Always => "always",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.key() == key)
    }

    /// As Settings names it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::WhenAsked => "When asked",
            Self::Always => "Before every pull request",
        }
    }
}

/// Default loopback endpoint for Change Review's local oMLX backend.
pub const DEFAULT_CHANGE_REVIEW_OMLX_ENDPOINT: &str = "http://127.0.0.1:8989";
/// Default model ID for Change Review's local oMLX backend.
pub const DEFAULT_CHANGE_REVIEW_OMLX_MODEL: &str = "Qwen4-35B-A3B-8bit";

/// Which backend executes Change Review's empirically replaceable stages
/// (`Stage::Check` and `Stage::Harm`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ChangeReviewBackend {
    /// Existing paid frontier pipeline across all stages (default).
    #[default]
    Paid,
    /// Hybrid pipeline: local oMLX (`Qwen4-35B-A3B-8bit`) for `Stage::Check`
    /// and `Stage::Harm`; Discovery, `Stage::Pair`, `Stage::Reading`, and
    /// `second-opinion` remain on paid frontier models.
    LocalOmlx,
}

impl ChangeReviewBackend {
    pub const ALL: [ChangeReviewBackend; 2] = [Self::Paid, Self::LocalOmlx];

    /// As written in `config.json`.
    pub fn key(self) -> &'static str {
        match self {
            Self::Paid => "paid",
            Self::LocalOmlx => "localOmlx",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|backend| backend.key() == key)
    }

    /// Accepts config keys as well as CLI-friendly aliases (`paid`,
    /// `localOmlx`, `local-omlx`, `local_omlx`, `local`, `omlx`).
    pub fn from_cli_key(key: &str) -> Option<Self> {
        match key.trim().to_ascii_lowercase().as_str() {
            "paid" | "frontier" => Some(Self::Paid),
            "localomlx" | "local-omlx" | "local_omlx" | "local" | "omlx" => Some(Self::LocalOmlx),
            _ => None,
        }
    }

    /// As Settings names it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Paid => "Paid frontier (default)",
            Self::LocalOmlx => "Local oMLX (Qwen4 hybrid)",
        }
    }
}

/// Validate and normalize a loopback HTTP endpoint URL (e.g. `http://127.0.0.1:8989`).
/// Refuses non-`http://` schemes, non-loopback hosts, userinfo, paths, queries,
/// fragments, and port 0 so local review traffic never leaves loopback.
pub fn normalize_loopback_http_endpoint(raw: &str) -> Option<String> {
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

/// Configuration for Change Review's local oMLX backend (`changeReviewLocalOmlx` in `config.json`).
///
/// Only non-secret settings (`endpoint` and `model`) are persisted here; any
/// local oMLX API key is read from Keychain (`OMLX_API_KEY`), the `OMLX_API_KEY`
/// environment variable, or `~/.omlx/{settings,config}.json` and never written
/// in plaintext to `config.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeReviewLocalOmlxConfig {
    /// Loopback oMLX server base URL (default: `http://127.0.0.1:8989`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// Model ID served by oMLX (default: `Qwen4-35B-A3B-8bit`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Snapshot of Change Review backend settings last synced between disk and
/// the UI, used as a merge baseline so unrelated app saves preserve external
/// CLI edits (`tempest review backend`) without racing against Settings refresh.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChangeReviewBackendBaseline {
    pub backend: Option<ChangeReviewBackend>,
    pub local_omlx: Option<ChangeReviewLocalOmlxConfig>,
    pub endpoint_invalid: bool,
    pub raw_invalid_endpoint: Option<Value>,
}

impl ChangeReviewBackendBaseline {
    pub fn from_config(config: &AppConfig) -> Self {
        Self {
            backend: config.change_review_backend,
            local_omlx: config.change_review_local_omlx.clone(),
            endpoint_invalid: config.change_review_local_omlx_endpoint_invalid,
            raw_invalid_endpoint: config.change_review_local_omlx_raw_invalid_endpoint.clone(),
        }
    }
}

impl ChangeReviewLocalOmlxConfig {
    pub fn normalized(self) -> Option<Self> {
        let endpoint = self.endpoint.as_deref().and_then(normalize_loopback_http_endpoint);
        let model = self
            .model
            .map(|m| m.trim().to_owned())
            .filter(|m| !m.is_empty() && !m.starts_with('-') && !m.chars().any(char::is_control));
        let cleaned = Self { endpoint, model };
        (cleaned.endpoint.is_some() || cleaned.model.is_some()).then_some(cleaned)
    }
}

/// Which Tempest MCP tools agents are offered. Unset means enabled.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_webpage: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_mermaid_diagram: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_markdown: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_control: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser_control: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser_eval: Option<bool>,
}

impl McpToolConfig {
    /// True when at least one tool is enabled.
    pub fn any_enabled(config: Option<&McpToolConfig>) -> bool {
        config.is_none_or(|c| {
            [
                c.show_webpage,
                c.show_mermaid_diagram,
                c.show_markdown,
                c.agent_control,
                c.browser_control,
            ]
            .iter()
            .any(|tool| *tool != Some(false))
        })
    }

    /// Explicit policy with every tool disabled (fail-closed fallback when a
    /// propagated host policy cannot be parsed).
    pub fn all_disabled() -> Self {
        Self {
            show_webpage: Some(false),
            show_mermaid_diagram: Some(false),
            show_markdown: Some(false),
            agent_control: Some(false),
            browser_control: Some(false),
            browser_eval: Some(false),
        }
    }

    /// Explicit booleans for every tool, suitable for propagating to a host.
    pub fn resolved(config: Option<&McpToolConfig>) -> Self {
        Self {
            show_webpage: Some(config.and_then(|c| c.show_webpage) != Some(false)),
            show_mermaid_diagram: Some(config.and_then(|c| c.show_mermaid_diagram) != Some(false)),
            show_markdown: Some(config.and_then(|c| c.show_markdown) != Some(false)),
            agent_control: Some(config.and_then(|c| c.agent_control) != Some(false)),
            browser_control: Some(config.and_then(|c| c.browser_control) != Some(false)),
            browser_eval: Some(config.and_then(|c| c.browser_eval) != Some(false)),
        }
    }

    /// Strictly parse a host-propagated `TEMPEST_MCP_TOOLS` JSON object.
    /// Requires the core four boolean fields to be present and non-null with no
    /// unknown keys so structurally incomplete or misspelled policies never
    /// fail open. `browserControl` and `browserEval` default to `false` when
    /// omitted by older Mac builds (browser driving is refused on hosts anyway).
    pub fn parse_strict_host_policy(raw: &str) -> Option<Self> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct StrictHostMcpPolicy {
            show_webpage: bool,
            show_mermaid_diagram: bool,
            show_markdown: bool,
            agent_control: bool,
            #[serde(default)]
            browser_control: bool,
            #[serde(default)]
            browser_eval: bool,
        }
        let parsed: StrictHostMcpPolicy = serde_json::from_str(raw).ok()?;
        Some(Self {
            show_webpage: Some(parsed.show_webpage),
            show_mermaid_diagram: Some(parsed.show_mermaid_diagram),
            show_markdown: Some(parsed.show_markdown),
            agent_control: Some(parsed.agent_control),
            browser_control: Some(parsed.browser_control),
            browser_eval: Some(parsed.browser_eval),
        })
    }
}

/// Which origins an agent-driven browser tab may visit without a user handoff.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserOriginPolicy {
    /// Local development origins (`localhost`, `127.0.0.1`, `[::1]`, `*.localhost`)
    /// plus explicitly allowlisted origins and origins handed back by the user.
    #[default]
    Localhost,
    /// Any `http:` or `https:` origin (opt-in; never unlocks dangerous schemes or `file:`).
    Any,
}

/// Settings for launching coding agents through oMLX (`omlx` in `config.json`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OmlxConfig {
    /// Optional oMLX server host (passed as `--host`). Unset uses oMLX's settings (`127.0.0.1`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Optional oMLX server port (passed as `--port`). Unset uses oMLX's settings (`8000`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Optional default model (passed as `--model` when no per-launch model is given).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl OmlxConfig {
    pub fn normalized(self) -> Option<Self> {
        let host = self.host.map(|h| h.trim().to_owned()).filter(|h| {
            !h.is_empty()
                && !h.starts_with('-')
                && !h.chars().any(|c| c.is_whitespace() || c.is_control())
        });
        let port = self.port.filter(|p| *p > 0);
        let model = self
            .model
            .map(|m| m.trim().to_owned())
            .filter(|m| !m.is_empty() && !m.starts_with('-') && !m.chars().any(char::is_control));
        let cleaned = Self { host, port, model };
        (cleaned.host.is_some() || cleaned.port.is_some() || cleaned.model.is_some())
            .then_some(cleaned)
    }
}

/// Agents' use of Mac apps (`computerUse` in `config.json`). Not in tempest2.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputerUseConfig {
    /// Off unless `true`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub enabled: bool,
    /// The user pressed Stop, and has not let agents go on since. Kept,
    /// because agents outlive a restart of Tempest.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stopped: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub apps: Vec<ApprovedApp>,
}

/// A Mac app the user lets agents use.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ApprovedApp {
    /// Its bundle identifier.
    pub id: String,
    /// What to call it.
    pub name: String,
}

/// Settings for agent-driven browser panes (`browserAutomation` in `config.json`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserAutomationConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_policy: Option<BrowserOriginPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_origins: Option<Vec<String>>,
    /// CSS hex color (`#RRGGBB`) for the agent-driving border and cursor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overlay_color: Option<String>,
    /// Animate cursor glide, highlight, and click ripple (default `true`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overlay_animations: Option<bool>,
    /// Allow `browser_eval` on non-localhost origins that are otherwise permitted (default `false`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eval_on_remote_origins: Option<bool>,
}

/// [`BrowserAutomationConfig`] with every default applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedBrowserAutomationConfig {
    pub origin_policy: BrowserOriginPolicy,
    pub allowed_origins: Vec<String>,
    pub overlay_color: Option<String>,
    pub overlay_animations: bool,
    pub eval_on_remote_origins: bool,
}

impl BrowserAutomationConfig {
    pub fn resolve(config: Option<&BrowserAutomationConfig>) -> ResolvedBrowserAutomationConfig {
        let default = BrowserAutomationConfig::default();
        let config = config.unwrap_or(&default);
        ResolvedBrowserAutomationConfig {
            origin_policy: config.origin_policy.unwrap_or_default(),
            allowed_origins: config.allowed_origins.clone().unwrap_or_default(),
            overlay_color: config.overlay_color.clone().filter(|c| is_hex_color(c)),
            overlay_animations: config.overlay_animations != Some(false),
            eval_on_remote_origins: config.eval_on_remote_origins == Some(true),
        }
    }
}

fn is_hex_color(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() == 7 && bytes[0] == b'#' && bytes[1..].iter().all(u8::is_ascii_hexdigit)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LanguageFormattingConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format_on_save: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_formatter: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FormattingConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format_on_save: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format_on_paste: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format_on_type: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_formatter: Option<String>,
    /// Soft timeout for one formatter run, in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<f64>,
    /// Overrides keyed by language id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub languages: Option<BTreeMap<String, LanguageFormattingConfig>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EditorSaveActionsConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trim_trailing_whitespace: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub insert_final_newline: Option<bool>,
}

pub const DEFAULT_SLOW_TASK_THRESHOLD_MS: u64 = 500;
pub const DEFAULT_EVENT_LOOP_LAG_THRESHOLD_MS: u64 = 200;
pub const MAX_PERF_THRESHOLD_MS: u64 = 60_000;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PerformanceLoggingConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slow_task_threshold_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_loop_lag_threshold_ms: Option<u64>,
}

/// [`PerformanceLoggingConfig`] with every default applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedPerformanceLoggingConfig {
    pub enabled: bool,
    pub slow_task_threshold_ms: u64,
    pub event_loop_lag_threshold_ms: u64,
}

impl PerformanceLoggingConfig {
    pub fn resolve(config: Option<&PerformanceLoggingConfig>) -> ResolvedPerformanceLoggingConfig {
        let default = PerformanceLoggingConfig::default();
        let config = config.unwrap_or(&default);
        ResolvedPerformanceLoggingConfig {
            enabled: config.enabled == Some(true),
            slow_task_threshold_ms: config
                .slow_task_threshold_ms
                .unwrap_or(DEFAULT_SLOW_TASK_THRESHOLD_MS),
            event_loop_lag_threshold_ms: config
                .event_loop_lag_threshold_ms
                .unwrap_or(DEFAULT_EVENT_LOOP_LAG_THRESHOLD_MS),
        }
    }

    /// Clamp a threshold from the UI to the range tempest2 accepts (`0..=60_000` ms).
    pub fn clamp_threshold_ms(value: f64, fallback: u64) -> u64 {
        if !value.is_finite() {
            return fallback;
        }
        value.clamp(0.0, MAX_PERF_THRESHOLD_MS as f64).round() as u64
    }
}

impl ResolvedPerformanceLoggingConfig {
    pub fn thresholds_are_default(self) -> bool {
        self.slow_task_threshold_ms == DEFAULT_SLOW_TASK_THRESHOLD_MS
            && self.event_loop_lag_threshold_ms == DEFAULT_EVENT_LOOP_LAG_THRESHOLD_MS
    }
}

impl AppConfig {
    /// Instructions for every ticket picked up from `tracker`, in any repository.
    pub fn auto_pickup_instructions(&self, tracker: IssueTracker) -> Option<&str> {
        match tracker {
            IssueTracker::Linear => self.linear_auto_pickup_instructions.as_deref(),
            IssueTracker::Ptrack => self.ptrack_auto_pickup_instructions.as_deref(),
        }
    }

    pub fn set_auto_pickup_instructions(
        &mut self,
        tracker: IssueTracker,
        instructions: Option<String>,
    ) {
        match tracker {
            IssueTracker::Linear => self.linear_auto_pickup_instructions = instructions,
            IssueTracker::Ptrack => self.ptrack_auto_pickup_instructions = instructions,
        }
    }

    /// Toggle `performanceLogging.enabled`, writing the same block shape as tempest2.
    pub fn set_performance_logging_enabled(&mut self, enabled: bool) {
        let resolved = PerformanceLoggingConfig::resolve(self.performance_logging.as_ref());
        self.performance_logging = Some(PerformanceLoggingConfig {
            enabled: Some(enabled),
            slow_task_threshold_ms: Some(resolved.slow_task_threshold_ms),
            event_loop_lag_threshold_ms: Some(resolved.event_loop_lag_threshold_ms),
        });
    }

    /// Update `performanceLogging.slowTaskThresholdMs`, clamped to `0..=60_000` ms.
    pub fn set_slow_task_threshold_ms(&mut self, ms: f64) {
        let resolved = PerformanceLoggingConfig::resolve(self.performance_logging.as_ref());
        let clamped =
            PerformanceLoggingConfig::clamp_threshold_ms(ms, DEFAULT_SLOW_TASK_THRESHOLD_MS);
        self.performance_logging = Some(PerformanceLoggingConfig {
            enabled: Some(resolved.enabled),
            slow_task_threshold_ms: Some(clamped),
            event_loop_lag_threshold_ms: Some(resolved.event_loop_lag_threshold_ms),
        });
    }

    /// Update `performanceLogging.eventLoopLagThresholdMs`, clamped to `0..=60_000` ms.
    pub fn set_event_loop_lag_threshold_ms(&mut self, ms: f64) {
        let resolved = PerformanceLoggingConfig::resolve(self.performance_logging.as_ref());
        let clamped =
            PerformanceLoggingConfig::clamp_threshold_ms(ms, DEFAULT_EVENT_LOOP_LAG_THRESHOLD_MS);
        self.performance_logging = Some(PerformanceLoggingConfig {
            enabled: Some(resolved.enabled),
            slow_task_threshold_ms: Some(resolved.slow_task_threshold_ms),
            event_loop_lag_threshold_ms: Some(clamped),
        });
    }

    /// Reset both performance-logging thresholds to their defaults (`500` ms and `200` ms),
    /// keeping `enabled` as it was.
    pub fn reset_performance_logging_thresholds(&mut self) {
        let resolved = PerformanceLoggingConfig::resolve(self.performance_logging.as_ref());
        self.performance_logging = Some(PerformanceLoggingConfig {
            enabled: Some(resolved.enabled),
            slow_task_threshold_ms: Some(DEFAULT_SLOW_TASK_THRESHOLD_MS),
            event_loop_lag_threshold_ms: Some(DEFAULT_EVENT_LOOP_LAG_THRESHOLD_MS),
        });
    }

    /// Whether opt-in PR Review and Change Review statistics gathering is enabled.
    /// Off unless explicitly turned on.
    pub fn review_telemetry_enabled(&self) -> bool {
        ReviewTelemetryConfig::resolve(self.review_telemetry.as_ref()).enabled
    }

    /// Toggle opt-in PR Review and Change Review statistics gathering.
    pub fn set_review_telemetry_enabled(&mut self, enabled: bool) {
        self.review_telemetry = Some(ReviewTelemetryConfig { enabled: Some(enabled) });
    }

    /// Whether the opt-in Change Review second-opinion shadow trial is enabled.
    /// Off unless explicitly turned on (`changeReviewSecondOpinion: true`).
    pub fn change_review_second_opinion_enabled(&self) -> bool {
        self.change_review_second_opinion == Some(true)
    }

    /// Toggle the opt-in Change Review second-opinion shadow trial.
    pub fn set_change_review_second_opinion_enabled(&mut self, enabled: bool) {
        self.change_review_second_opinion = Some(enabled);
    }

    /// Which backend executes Change Review's replaceable stages (`Stage::Check`
    /// and `Stage::Harm`). Defaults to [`ChangeReviewBackend::Paid`].
    pub fn change_review_backend(&self) -> ChangeReviewBackend {
        self.change_review_backend.unwrap_or_default()
    }

    /// Switch Change Review between paid frontier and local oMLX hybrid backends.
    pub fn set_change_review_backend(&mut self, backend: ChangeReviewBackend) {
        self.change_review_backend = Some(backend);
    }

    /// True when `config.json` specified a non-empty `changeReviewLocalOmlx.endpoint`
    /// that failed loopback validation. In that case local oMLX refuses to fall
    /// back to default port 8989 so neither review data nor credentials are
    /// misrouted to another service.
    /// Clear the invalid-endpoint state after the user explicitly replaces or
    /// clears `changeReviewLocalOmlx.endpoint`.
    pub fn clear_invalid_change_review_local_omlx_endpoint(&mut self) {
        self.change_review_local_omlx_endpoint_invalid = false;
        self.change_review_local_omlx_raw_invalid_endpoint = None;
    }

    /// Clear the legacy plaintext `changeReviewLocalOmlx.apiKey` after it has
    /// been safely migrated into Keychain (or verified already present there)
    /// so the next `on_disk()` write removes it from `config.json` (F17).
    pub fn clear_legacy_change_review_local_omlx_api_key(&mut self) {
        self.legacy_change_review_local_omlx_api_key = None;
    }

    pub fn change_review_local_omlx_endpoint_invalid(&self) -> bool {
        self.change_review_local_omlx_endpoint_invalid
    }

    /// Resolved loopback endpoint URL for Change Review's local oMLX backend.
    pub fn change_review_local_omlx_endpoint(&self) -> String {
        self.change_review_local_omlx
            .as_ref()
            .and_then(|c| c.endpoint.as_deref())
            .and_then(normalize_loopback_http_endpoint)
            .unwrap_or_else(|| DEFAULT_CHANGE_REVIEW_OMLX_ENDPOINT.to_owned())
    }

    /// Resolved model ID for Change Review's local oMLX backend.
    pub fn change_review_local_omlx_model(&self) -> String {
        self.change_review_local_omlx
            .as_ref()
            .and_then(|c| c.model.as_deref())
            .map(str::trim)
            .filter(|m| !m.is_empty() && !m.starts_with('-') && !m.chars().any(char::is_control))
            .map(str::to_owned)
            .unwrap_or_else(|| DEFAULT_CHANGE_REVIEW_OMLX_MODEL.to_owned())
    }

    /// Resolved PR Auto-Review configuration with defaults applied.
    pub fn pr_auto_review_config(&self) -> PrAutoReviewConfig {
        self.pr_auto_review.clone().unwrap_or_default()
    }
}

/// Opt-in local statistics for PR Review and Change Review (`reviewTelemetry` in `config.json`).
/// Off by default; never sends data anywhere automatically.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewTelemetryConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

/// [`ReviewTelemetryConfig`] with defaults applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedReviewTelemetryConfig {
    pub enabled: bool,
}

impl ReviewTelemetryConfig {
    pub fn resolve(config: Option<&ReviewTelemetryConfig>) -> ResolvedReviewTelemetryConfig {
        ResolvedReviewTelemetryConfig { enabled: config.and_then(|c| c.enabled) == Some(true) }
    }
}

pub const DEFAULT_NOTIFICATION_SOUND: &str = "Glass";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationsConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub silenced: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notify_on_needs_input: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notify_on_turn_finished: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub play_sound: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sound_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_dock_badge: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub muted_worktree_paths: Option<Vec<String>>,
}

/// [`NotificationsConfig`] with every default applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedNotificationsConfig {
    pub silenced: bool,
    pub notify_on_needs_input: bool,
    pub notify_on_turn_finished: bool,
    pub play_sound: bool,
    pub sound_name: String,
    pub show_dock_badge: bool,
    pub muted_worktree_paths: Vec<String>,
}

impl NotificationsConfig {
    pub fn resolve(config: Option<&NotificationsConfig>) -> ResolvedNotificationsConfig {
        let default = NotificationsConfig::default();
        let config = config.unwrap_or(&default);
        ResolvedNotificationsConfig {
            silenced: config.silenced == Some(true),
            notify_on_needs_input: config.notify_on_needs_input != Some(false),
            notify_on_turn_finished: config.notify_on_turn_finished != Some(false),
            play_sound: config.play_sound == Some(true),
            sound_name: config
                .sound_name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_NOTIFICATION_SOUND.to_owned()),
            show_dock_badge: config.show_dock_badge != Some(false),
            muted_worktree_paths: config.muted_worktree_paths.clone().unwrap_or_default(),
        }
    }
}

/// Default cooldown period (minutes) before a PR is automatically reviewed.
pub const DEFAULT_AUTO_REVIEW_COOLDOWN_MINUTES: u32 = 10;
/// Default maximum number of automatic reviews per PR.
pub const DEFAULT_MAX_AUTO_REVIEWS: u32 = 1;
/// Default maximum number of concurrent PR reviews running at the same time.
pub const DEFAULT_MAX_CONCURRENT_AUTO_REVIEWS: u32 = 1;

/// Which repositories PR Auto-Review applies to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutoReviewRepoPolicy {
    /// Turned off entirely.
    #[default]
    Off,
    /// Apply to all repositories unless listed in `block_list`.
    AllExceptBlocked,
    /// Apply to no repositories unless listed in `allow_list`.
    AllowListOnly,
}

impl AutoReviewRepoPolicy {
    pub const ALL: [Self; 3] = [Self::AllExceptBlocked, Self::AllowListOnly, Self::Off];

    pub fn key(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::AllExceptBlocked => "allExceptBlocked",
            Self::AllowListOnly => "allowListOnly",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.key() == key)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::AllExceptBlocked => "All repositories (except block list)",
            Self::AllowListOnly => "Only repositories on allow list",
            Self::Off => "Turn off entirely",
        }
    }
}

fn auto_review_repo_key(slug: &str) -> Option<String> {
    let (owner, repo) = slug.trim().split_once('/')?;
    let mut owner_chars = owner.chars();
    let owner_ok = owner_chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && owner_chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    let repo_ok = !repo.is_empty()
        && repo != "."
        && repo != ".."
        && repo.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    (owner_ok && repo_ok).then(|| format!("{owner}/{repo}").to_ascii_lowercase())
}

/// User configuration for PR Auto-Review, persisted under `prAutoReview` in `config.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PrAutoReviewConfig {
    /// Global master toggle shown on the top toolbar next to Notifications.
    /// `Some(false)` disables all automatic reviews regardless of `policy`.
    /// `None` or `Some(true)` defers to `policy`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub globally_enabled: Option<bool>,
    /// Repository inclusion policy.
    #[serde(default)]
    pub policy: AutoReviewRepoPolicy,
    /// Repositories (`owner/repo`) excluded when `policy == AllExceptBlocked`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub block_list: Vec<String>,
    /// Repositories (`owner/repo`) included when `policy == AllowListOnly`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_list: Vec<String>,
    /// Minimum minutes to wait after PR creation / readiness / push before auto-reviewing.
    /// Defaults to [`DEFAULT_AUTO_REVIEW_COOLDOWN_MINUTES`] (10 minutes); users may
    /// intentionally lower this in Settings or `config.json` down to 1 minute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown_minutes: Option<u32>,
    /// Maximum automatic reviews per PR. Defaults to [`DEFAULT_MAX_AUTO_REVIEWS`] (1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_auto_reviews: Option<u32>,
    /// Maximum number of Tempest PR reviews allowed to run concurrently.
    /// Defaults to [`DEFAULT_MAX_CONCURRENT_AUTO_REVIEWS`] (1); extra reviews queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_reviews: Option<u32>,
}

impl PrAutoReviewConfig {
    /// Whether the global master switch is enabled (not toggled off on the toolbar).
    pub fn is_globally_enabled(&self) -> bool {
        self.globally_enabled != Some(false)
    }

    /// Whether automatic reviews will actively run for at least some repositories.
    pub fn is_active(&self) -> bool {
        self.is_globally_enabled() && self.policy != AutoReviewRepoPolicy::Off
    }

    pub fn effective_cooldown_minutes(&self) -> u32 {
        self.cooldown_minutes.unwrap_or(DEFAULT_AUTO_REVIEW_COOLDOWN_MINUTES).clamp(1, 24 * 60)
    }

    pub fn effective_cooldown_ms(&self) -> u64 {
        u64::from(self.effective_cooldown_minutes()) * 60_000
    }

    pub fn effective_max_auto_reviews(&self) -> u32 {
        self.max_auto_reviews.unwrap_or(DEFAULT_MAX_AUTO_REVIEWS).clamp(1, 50)
    }

    pub fn effective_max_concurrent_reviews(&self) -> usize {
        self.max_concurrent_reviews.unwrap_or(DEFAULT_MAX_CONCURRENT_AUTO_REVIEWS).clamp(1, 10)
            as usize
    }

    /// Whether `slug` is a valid GitHub `owner/repo` accepted by auto-review policies
    /// (supports repositories like `acme/.github`).
    pub fn is_valid_repo_slug(slug: &str) -> bool {
        auto_review_repo_key(slug).is_some()
    }

    /// Whether `owner/repo` is permitted by the configured repository policy
    /// (independent of the global master toggle).
    pub fn policy_allows_repo(&self, owner: &str, repo: &str) -> bool {
        let Some(key) = auto_review_repo_key(&format!("{owner}/{repo}")) else {
            return false;
        };
        match self.policy {
            AutoReviewRepoPolicy::Off => false,
            AutoReviewRepoPolicy::AllExceptBlocked => !self
                .block_list
                .iter()
                .any(|s| auto_review_repo_key(s).as_deref() == Some(key.as_str())),
            AutoReviewRepoPolicy::AllowListOnly => self
                .allow_list
                .iter()
                .any(|s| auto_review_repo_key(s).as_deref() == Some(key.as_str())),
        }
    }

    /// Whether `owner/repo` is allowed when BOTH the global toggle and repo policy are checked.
    pub fn allows_repo(&self, owner: &str, repo: &str) -> bool {
        self.is_globally_enabled() && self.policy_allows_repo(owner, repo)
    }

    pub fn is_empty(&self) -> bool {
        self.globally_enabled.is_none()
            && self.policy == AutoReviewRepoPolicy::Off
            && self.block_list.is_empty()
            && self.allow_list.is_empty()
            && self.cooldown_minutes.is_none()
            && self.max_auto_reviews.is_none()
            && self.max_concurrent_reviews.is_none()
    }

    /// Deduplicate and validate repo slugs, clamp numeric limits, and return
    /// `None` when everything is at defaults so `config.json` stays tidy.
    pub fn normalized(mut self) -> Option<Self> {
        let dedup_repos = |list: Vec<String>| {
            let mut out: Vec<String> = Vec::new();
            for slug in list {
                let trimmed = slug.trim();
                if let Some(key) = auto_review_repo_key(trimmed)
                    && !out
                        .iter()
                        .any(|seen| auto_review_repo_key(seen).as_deref() == Some(key.as_str()))
                {
                    out.push(trimmed.to_owned());
                }
            }
            out
        };
        self.block_list = dedup_repos(self.block_list);
        self.allow_list = dedup_repos(self.allow_list);
        if self.globally_enabled == Some(true) {
            self.globally_enabled = None;
        }
        self.cooldown_minutes = self.cooldown_minutes.map(|m| m.clamp(1, 24 * 60));
        if self.cooldown_minutes == Some(DEFAULT_AUTO_REVIEW_COOLDOWN_MINUTES) {
            self.cooldown_minutes = None;
        }
        self.max_auto_reviews = self.max_auto_reviews.map(|n| n.clamp(1, 50));
        if self.max_auto_reviews == Some(DEFAULT_MAX_AUTO_REVIEWS) {
            self.max_auto_reviews = None;
        }
        self.max_concurrent_reviews = self.max_concurrent_reviews.map(|n| n.clamp(1, 10));
        if self.max_concurrent_reviews == Some(DEFAULT_MAX_CONCURRENT_AUTO_REVIEWS) {
            self.max_concurrent_reviews = None;
        }
        (!self.is_empty()).then_some(self)
    }
}

/// What a pull request is watched for from the start, before anyone
/// chooses for it in the Session panel. Not in tempest2.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrDefaultsConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_fix: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_when_ready: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_archive: Option<bool>,
    /// When the first of them was turned on (ISO 8601): pull requests
    /// opened before then are left as they are.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
}

impl PrDefaultsConfig {
    pub fn any_on(&self) -> bool {
        [self.auto_fix, self.merge_when_ready, self.auto_archive].contains(&Some(true))
    }

    /// Turn one default on or off. Turning the first one on starts the
    /// clock at `now_iso`; turning the last one off stops it.
    pub fn set(&mut self, which: fn(&mut Self) -> &mut Option<bool>, on: bool, now_iso: String) {
        let was_on = self.any_on();
        *which(self) = on.then_some(true);
        if !self.any_on() {
            self.since = None;
        } else if !was_on || self.since.is_none() {
            self.since = Some(now_iso);
        }
    }
}

/// The user's settings.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    pub worktree_root: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jj_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claude_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gh_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pi_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_path: Option<String>,
    /// Path to the Antigravity CLI (`agy`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub antigravity_path: Option<String>,
    /// Path to the Mistral Vibe CLI (`vibe`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vibe_path: Option<String>,
    /// Path to `omlx-cli` (or `omlx`). Left empty, Tempest checks `PATH` and `/Applications/oMLX.app`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub omlx_path: Option<String>,
    pub claude_args: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pi_args: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_args: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub antigravity_args: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vibe_args: Option<Vec<String>>,
    /// Extra arguments passed to `omlx-cli launch <tool>` before `--`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub omlx_args: Option<Vec<String>>,
    /// Optional server host, port, and default model for oMLX launches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub omlx: Option<OmlxConfig>,
    /// Names of environment variables passed to each agent at launch. The
    /// values live in the Keychain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claude_env_var_names: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pi_env_var_names: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_env_var_names: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub antigravity_env_var_names: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vibe_env_var_names: Option<Vec<String>>,
    /// Terminal editor for "open in editor", e.g. `nvim`. Defaults to `nvim`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub editor: Option<String>,
    /// Pane a new worktree opens with.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_pane_kind: Option<PaneTabKind>,
    /// Vim keybindings in the built-in editor. Keeps tempest2's key name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monaco_vim_mode: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme: Option<Theme>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_tools: Option<McpToolConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser_automation: Option<BrowserAutomationConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub computer_use: Option<ComputerUseConfig>,
    /// Command id → keystroke ("cmd+shift+p", or a chord "cmd+k cmd+s").
    /// `None` unbinds the command's default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keybindings: Option<BTreeMap<String, Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lsp_disabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription_quotas_disabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sessions_on_quit: Option<SessionsOnQuit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub formatting: Option<FormattingConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub editor_save_actions: Option<EditorSaveActionsConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub performance_logging: Option<PerformanceLoggingConfig>,
    /// Opt-in local statistics for PR Review and Change Review. Off unless `enabled: true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_telemetry: Option<ReviewTelemetryConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notifications: Option<NotificationsConfig>,
    /// Whether a released build looks for a newer release in the
    /// background. Not in tempest2, which had no updater. On unless `false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_for_updates: Option<bool>,
    /// Whether an update found in the background is downloaded and put in
    /// place when Tempest quits, without asking. Off unless `true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_updates_on_quit: Option<bool>,
    /// Whether PR Review automatically pre-builds PR comprehension guides
    /// in the background for triage-ready PRs waiting on your review.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_guide_prebuild: Option<bool>,
    /// Repositories (`owner/repo`) PR Review leaves out of its lists and
    /// fetches nothing about.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_review_ignored_repos: Option<Vec<String>>,
    /// Whether PR Review lists only pull requests updated in the last
    /// week. Off unless `true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_review_recent_only: Option<bool>,
    /// PR Triage setup: area of responsibility, extra criteria, containment limits, and agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_triage: Option<crate::pr::triage::PrTriageConfig>,
    /// PR Auto-Review settings: global toggle, repository allow/block policy,
    /// cooldown period, and automatic review limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_auto_review: Option<PrAutoReviewConfig>,
    /// Global cap on concurrently active (not idle) agents when starting a
    /// multi-agent fan-out run or picking up a ticket. Defaults to [`crate::fan_out::DEFAULT_MAX_CONCURRENT_AGENTS`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_concurrent_agents: Option<usize>,
    /// Turn off copying gitignored files matched by `.worktreeinclude` into
    /// newly created worktrees.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_include_disabled: Option<bool>,
    /// How worktrees under each repository are ordered in the sidebar.
    /// Unset means manual ordering.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_order: Option<WorktreeOrder>,
    /// What new pull requests are watched for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_defaults: Option<PrDefaultsConfig>,
    /// When agents review a change before a pull request. Unset means
    /// when asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_review: Option<ChangeReviewMode>,
    /// Opt-in shadow trial that independently asks `gpt-6.1-terra` (medium)
    /// about eligible focused Follow-ups in newly added files and logs only
    /// local metrics without altering the review report. Off unless `true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_review_second_opinion: Option<bool>,
    /// Backend for Change Review's empirically replaceable stages (`Stage::Check`
    /// and `Stage::Harm`). Unset means paid frontier (`paid`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_review_backend: Option<ChangeReviewBackend>,
    /// Optional loopback endpoint and model ID override for Change Review's
    /// local oMLX backend (secrets live in Keychain / env / oMLX config, never
    /// in `config.json`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_review_local_omlx: Option<ChangeReviewLocalOmlxConfig>,
    /// In-memory flag set when `config.json` contained a non-empty invalid
    /// `changeReviewLocalOmlx.endpoint`, preventing silent fallback to port 8989.
    #[serde(skip)]
    pub change_review_local_omlx_endpoint_invalid: bool,
    /// Raw rejected `changeReviewLocalOmlx.endpoint` JSON value from disk,
    /// preserved across unrelated saves (`on_disk`) so saving another field
    /// never silently erases the invalid endpoint and authorizes port 8989.
    #[serde(skip)]
    pub change_review_local_omlx_raw_invalid_endpoint: Option<Value>,
    /// Legacy plaintext `changeReviewLocalOmlx.apiKey` read from an older
    /// `config.json`. Preserved on unrelated saves until explicitly cleared
    /// after Keychain migration succeeds (F17), so a failed startup migration
    /// never loses the user's only credential.
    #[serde(skip)]
    pub legacy_change_review_local_omlx_api_key: Option<String>,
    /// When this Mac counts as too busy for a new worktree, which then
    /// goes to an SSH host that takes work.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement: Option<crate::placement::PlacementConfig>,
    /// Whether automatic ticket pickup is switched off for every repository,
    /// from Linear and ptrack alike, whatever their own settings say. On
    /// unless `true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_pickup_disabled: Option<bool>,
    /// Additional custom instructions appended to the initial agent prompt for
    /// automatically picked-up Linear tickets across all repositories.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub linear_auto_pickup_instructions: Option<String>,
    /// The same for tickets picked up from ptrack.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ptrack_auto_pickup_instructions: Option<String>,
    /// Top-level keys this version does not interpret, written back as read.
    #[serde(flatten)]
    pub unknown: Map<String, Value>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            worktree_root: home_dir().join("tempest/worktrees").to_string_lossy().into_owned(),
            jj_path: None,
            git_path: None,
            claude_path: None,
            gh_path: None,
            pi_path: None,
            codex_path: None,
            antigravity_path: None,
            vibe_path: None,
            omlx_path: None,
            claude_args: vec!["--dangerously-skip-permissions".to_owned()],
            pi_args: None,
            codex_args: None,
            antigravity_args: None,
            vibe_args: None,
            omlx_args: None,
            omlx: None,
            claude_env_var_names: None,
            pi_env_var_names: None,
            codex_env_var_names: None,
            antigravity_env_var_names: None,
            vibe_env_var_names: None,
            editor: None,
            default_pane_kind: Some(PaneTabKind::Claude),
            monaco_vim_mode: None,
            theme: None,
            mcp_tools: None,
            browser_automation: None,
            computer_use: None,
            keybindings: None,
            lsp_disabled: None,
            subscription_quotas_disabled: None,
            sessions_on_quit: None,
            formatting: None,
            editor_save_actions: None,
            performance_logging: None,
            review_telemetry: None,
            notifications: None,
            check_for_updates: None,
            install_updates_on_quit: None,
            pr_guide_prebuild: None,
            pr_review_ignored_repos: None,
            pr_review_recent_only: None,
            pr_triage: None,
            pr_auto_review: None,
            max_concurrent_agents: None,
            worktree_include_disabled: None,
            worktree_order: None,
            pr_defaults: None,
            change_review: None,
            change_review_second_opinion: None,
            change_review_backend: None,
            change_review_local_omlx: None,
            change_review_local_omlx_endpoint_invalid: false,
            change_review_local_omlx_raw_invalid_endpoint: None,
            legacy_change_review_local_omlx_api_key: None,
            placement: None,
            auto_pickup_disabled: None,
            linear_auto_pickup_instructions: None,
            ptrack_auto_pickup_instructions: None,
            unknown: Map::new(),
        }
    }
}

/// Where worktrees go when the settings do not say: `~/tempest/worktrees`,
/// or `~/tempest/workspaces` for someone who already has worktrees there
/// from before the default was renamed.
pub fn default_worktree_root(home: &Path) -> String {
    let (new, old) = (home.join("tempest/worktrees"), home.join("tempest/workspaces"));
    let root = if !new.exists() && old.is_dir() { old } else { new };
    root.to_string_lossy().into_owned()
}

/// Keys [`AppConfig`] reads. Everything else at the top level is passed through.
const KNOWN_KEYS: &[&str] = &[
    "worktreeRoot",
    // What worktreeRoot was called before; read when it is absent, never written.
    "workspaceRoot",
    "jjPath",
    "gitPath",
    "claudePath",
    "ghPath",
    "piPath",
    "codexPath",
    "antigravityPath",
    "vibePath",
    "omlxPath",
    "claudeArgs",
    "piArgs",
    "codexArgs",
    "antigravityArgs",
    "vibeArgs",
    "omlxArgs",
    "omlx",
    "claudeEnvVarNames",
    "piEnvVarNames",
    "codexEnvVarNames",
    "antigravityEnvVarNames",
    "vibeEnvVarNames",
    "editor",
    "defaultPaneKind",
    "monacoVimMode",
    "theme",
    "mcpTools",
    "browserAutomation",
    "computerUse",
    "keybindings",
    "lspDisabled",
    "subscriptionQuotasDisabled",
    "sessionsOnQuit",
    "formatting",
    "editorSaveActions",
    "performanceLogging",
    "reviewTelemetry",
    "notifications",
    "checkForUpdates",
    "installUpdatesOnQuit",
    "prGuidePrebuild",
    "prReviewIgnoredRepos",
    "prReviewRecentOnly",
    "prTriage",
    "prAutoReview",
    "maxConcurrentAgents",
    "worktreeIncludeDisabled",
    "worktreeOrder",
    "prDefaults",
    "changeReview",
    "changeReviewSecondOpinion",
    "changeReviewBackend",
    "changeReviewLocalOmlx",
    "placement",
    "autoPickupDisabled",
    "linearAutoPickupInstructions",
    "ptrackAutoPickupInstructions",
];

fn string(object: &Map<String, Value>, key: &str) -> Option<String> {
    object.get(key)?.as_str().map(str::to_owned)
}

fn non_empty_string(object: &Map<String, Value>, key: &str) -> Option<String> {
    string(object, key).filter(|text| !text.is_empty())
}

fn boolean(object: &Map<String, Value>, key: &str) -> Option<bool> {
    object.get(key)?.as_bool()
}

fn number(object: &Map<String, Value>, key: &str) -> Option<f64> {
    object.get(key)?.as_f64().filter(|n| n.is_finite())
}

/// An array whose items are all strings; anything else is rejected whole.
fn string_array(object: &Map<String, Value>, key: &str) -> Option<Vec<String>> {
    object.get(key)?.as_array()?.iter().map(|item| item.as_str().map(str::to_owned)).collect()
}

fn section<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a Map<String, Value>> {
    object.get(key)?.as_object()
}

/// `Some(value)` unless it equals the all-unset default.
fn unless_empty<T: Default + PartialEq>(value: T) -> Option<T> {
    (value != T::default()).then_some(value)
}

fn normalize_mcp_tools(raw: &Map<String, Value>) -> Option<McpToolConfig> {
    unless_empty(McpToolConfig {
        show_webpage: boolean(raw, "showWebpage"),
        show_mermaid_diagram: boolean(raw, "showMermaidDiagram"),
        show_markdown: boolean(raw, "showMarkdown"),
        agent_control: boolean(raw, "agentControl"),
        browser_control: boolean(raw, "browserControl"),
        browser_eval: boolean(raw, "browserEval"),
    })
}

fn normalize_omlx(raw: &Map<String, Value>) -> Option<OmlxConfig> {
    let port = raw.get("port").and_then(Value::as_u64).and_then(|p| u16::try_from(p).ok());
    OmlxConfig { host: string(raw, "host"), port, model: string(raw, "model") }.normalized()
}

/// Length of an RFC 3986 scheme prefix anchored strictly at the start of `rest`
/// (`<scheme>://`, mistyped `<scheme>:/`, or scheme-relative `//`), so `://`
/// or `:/` substrings inside a password can never be mistaken for a scheme (F2/F6).
fn anchored_scheme_prefix_len(rest: &str) -> usize {
    if rest.starts_with("//") {
        return 2;
    }
    let bytes = rest.as_bytes();
    if bytes.first().is_some_and(u8::is_ascii_alphabetic) {
        let mut i = 1;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'+' | b'-' | b'.'))
        {
            i += 1;
        }
        if rest[i..].starts_with("://") {
            return i + 3;
        }
        if rest[i..].starts_with(":/") {
            return i + 2;
        }
    }
    0
}

/// Sanitize a rejected invalid `changeReviewLocalOmlx.endpoint` JSON value so
/// no credentials embedded in URL userinfo (`user:pass@`, including passwords
/// containing `/`, `?`, `#`, `:/`, `://`, scheme-relative `//`, or mistyped
/// `http:/`), query/fragment tails (`?...`, `#...`, even when the query itself
/// contains `@`), or non-string containers (arrays or objects holding nested
/// URLs/keys) are ever persisted or copied, while preserving invalid-endpoint
/// rejection on reload (F9/F2/F3/F5/F6/F1/F8).
fn redact_invalid_endpoint_userinfo(val: &Value) -> Value {
    match val {
        Value::String(s) => {
            let trimmed_start = s.len() - s.trim_start().len();
            let rest = &s[trimmed_start..];
            let prefix_len = anchored_scheme_prefix_len(rest);
            let prefix = &s[..trimmed_start + prefix_len];
            let after_prefix = &rest[prefix_len..];

            let first_qf = after_prefix.find(['?', '#']);
            let last_at = after_prefix.rfind('@');

            let redacted = match (first_qf, last_at) {
                // Case 1: `@` appears AFTER `?` or `#` (either an `@` inside a
                // query string like `localhost:8989/v1?user=me@ex&api_key=SECRET`,
                // or a password containing `?`/`#` like `alice:p?w@localhost:8989`).
                (Some(qf_rel), Some(at_rel)) if at_rel > qf_rel => {
                    let before_qf = &after_prefix[..qf_rel];
                    let after_at = &after_prefix[at_rel + 1..];
                    let tail_is_bare_host_port = !after_at.is_empty()
                        && after_at.bytes().all(|b| {
                            b.is_ascii_alphanumeric()
                                || matches!(b, b'.' | b'-' | b':' | b'[' | b']')
                        });
                    if !before_qf.contains('/') && tail_is_bare_host_port {
                        // Password contained `?` or `#` before `@host[:port]`.
                        format!("{prefix}[REDACTED]@{after_at}")
                    } else {
                        // Ambiguous combination of `/` + `?`/`#` + `@` (such as
                        // `@` inside a query string OR a password containing
                        // both `/` and `?`/`#`): redact both sides while
                        // keeping the `?`/`#` rejection marker (F1/F2/F5/F8).
                        let delim = after_prefix.as_bytes()[qf_rel] as char;
                        format!("{prefix}[REDACTED]{delim}[REDACTED]")
                    }
                }
                // Case 2: `@` appears with no `?`/`#` before it (normal userinfo,
                // or password containing `/`, `:/`, `://`, optionally followed by
                // a query/fragment after `@`).
                (_, Some(at_rel)) => {
                    let mut out = format!("{prefix}[REDACTED]{}", &after_prefix[at_rel..]);
                    if let Some(qf_idx) = out.find(['?', '#']) {
                        let delim = out.as_bytes()[qf_idx] as char;
                        out.truncate(qf_idx);
                        out.push(delim);
                        out.push_str("[REDACTED]");
                    }
                    out
                }
                // Case 3: no `@`, only query/fragment (`http://localhost:8989/?api_key=...`).
                (Some(qf_rel), None) => {
                    let delim = after_prefix.as_bytes()[qf_rel] as char;
                    format!("{prefix}{}{delim}[REDACTED]", &after_prefix[..qf_rel])
                }
                // Case 4: no `@`, no `?`, no `#`.
                (None, None) => s.clone(),
            };
            Value::String(redacted)
        }
        // Non-string containers (arrays or objects) could hold nested URLs or
        // `apiKey` fields (F5/F6); replace them with an invalid-endpoint
        // sentinel string that carries no secrets and still fails validation.
        Value::Array(_) | Value::Object(_) => {
            Value::String("[REDACTED-INVALID-ENDPOINT]".to_owned())
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => val.clone(),
    }
}

fn normalize_change_review_local_omlx(
    raw: &Map<String, Value>,
) -> Option<ChangeReviewLocalOmlxConfig> {
    ChangeReviewLocalOmlxConfig { endpoint: string(raw, "endpoint"), model: string(raw, "model") }
        .normalized()
}

fn normalize_browser_automation(raw: &Map<String, Value>) -> Option<BrowserAutomationConfig> {
    let origin_policy = match raw.get("originPolicy").and_then(Value::as_str) {
        Some("localhost") => Some(BrowserOriginPolicy::Localhost),
        Some("any") => Some(BrowserOriginPolicy::Any),
        _ => None,
    };
    let allowed_origins = raw.get("allowedOrigins").and_then(Value::as_array).map(|items| {
        let mut unique = Vec::new();
        for item in items.iter().filter_map(Value::as_str) {
            if let Some(origin) = crate::browser::policy::canonical_origin(item)
                && !unique.contains(&origin)
            {
                unique.push(origin);
            }
        }
        unique
    });
    let overlay_color =
        string(raw, "overlayColor").map(|s| s.trim().to_owned()).filter(|s| is_hex_color(s));
    unless_empty(BrowserAutomationConfig {
        origin_policy,
        allowed_origins,
        overlay_color,
        overlay_animations: boolean(raw, "overlayAnimations"),
        eval_on_remote_origins: boolean(raw, "evalOnRemoteOrigins"),
    })
}

fn normalize_computer_use(raw: &Map<String, Value>) -> Option<ComputerUseConfig> {
    let mut apps: Vec<ApprovedApp> = Vec::new();
    for app in raw.get("apps").and_then(Value::as_array).into_iter().flatten() {
        let Some(app) = app.as_object() else { continue };
        let Some(id) = non_empty_string(app, "id") else { continue };
        if !apps.iter().any(|known| known.id.eq_ignore_ascii_case(&id)) {
            let name = non_empty_string(app, "name").unwrap_or_else(|| id.clone());
            apps.push(ApprovedApp { id, name });
        }
    }
    unless_empty(ComputerUseConfig {
        enabled: boolean(raw, "enabled") == Some(true),
        stopped: boolean(raw, "stopped") == Some(true),
        apps,
    })
}

fn normalize_language_formatting(raw: &Map<String, Value>) -> Option<LanguageFormattingConfig> {
    unless_empty(LanguageFormattingConfig {
        format_on_save: boolean(raw, "formatOnSave"),
        default_formatter: non_empty_string(raw, "defaultFormatter"),
    })
}

/// Normalize a formatting block from disk. Also used for per-repo overrides.
pub fn normalize_formatting(raw: &Value) -> Option<FormattingConfig> {
    let raw = raw.as_object()?;
    let languages = section(raw, "languages").and_then(|languages| {
        let languages: BTreeMap<_, _> = languages
            .iter()
            .filter_map(|(language, value)| {
                Some((language.clone(), normalize_language_formatting(value.as_object()?)?))
            })
            .collect();
        (!languages.is_empty()).then_some(languages)
    });
    unless_empty(FormattingConfig {
        format_on_save: boolean(raw, "formatOnSave"),
        format_on_paste: boolean(raw, "formatOnPaste"),
        format_on_type: boolean(raw, "formatOnType"),
        default_formatter: non_empty_string(raw, "defaultFormatter"),
        timeout_ms: number(raw, "timeoutMs").filter(|ms| *ms > 0.),
        languages,
    })
}

/// Normalize a save-actions block from disk. Also used for per-repo overrides.
pub fn normalize_editor_save_actions(raw: &Value) -> Option<EditorSaveActionsConfig> {
    let raw = raw.as_object()?;
    unless_empty(EditorSaveActionsConfig {
        trim_trailing_whitespace: boolean(raw, "trimTrailingWhitespace"),
        insert_final_newline: boolean(raw, "insertFinalNewline"),
    })
}

/// A cheap shape check; the keystroke parser in the UI is the authority.
fn looks_like_keystroke(stroke: &str) -> bool {
    !stroke.trim().is_empty()
        && stroke.chars().all(|c| c.is_ascii_alphanumeric() || "+-[]\\=`',./;? ".contains(c))
}

fn normalize_keybindings(raw: &Map<String, Value>) -> BTreeMap<String, Option<String>> {
    raw.iter()
        .filter(|(id, _)| !id.is_empty())
        .filter_map(|(id, stroke)| match stroke {
            Value::Null => Some((id.clone(), None)),
            Value::String(stroke) if looks_like_keystroke(stroke) => {
                Some((id.clone(), Some(stroke.clone())))
            }
            _ => None,
        })
        .collect()
}

fn normalize_performance_logging(raw: &Map<String, Value>) -> Option<PerformanceLoggingConfig> {
    let threshold = |key| number(raw, key).filter(|ms| *ms >= 0.).map(|ms| ms.round() as u64);
    unless_empty(PerformanceLoggingConfig {
        enabled: boolean(raw, "enabled"),
        slow_task_threshold_ms: threshold("slowTaskThresholdMs"),
        event_loop_lag_threshold_ms: threshold("eventLoopLagThresholdMs"),
    })
}

fn normalize_review_telemetry(raw: &Map<String, Value>) -> Option<ReviewTelemetryConfig> {
    unless_empty(ReviewTelemetryConfig { enabled: boolean(raw, "enabled") })
}

fn normalize_notifications(raw: &Map<String, Value>) -> Option<NotificationsConfig> {
    // The old name first: Tempest saves both alike, so where they differ an
    // older build, which knows only the old one, changed it since.
    let list = |key| raw.get(key).and_then(Value::as_array);
    let muted = list("mutedWorkspacePaths").or_else(|| list("mutedWorktreePaths")).map(|paths| {
        let mut unique: Vec<String> = Vec::new();
        for path in paths.iter().filter_map(Value::as_str) {
            if !path.trim().is_empty() && !unique.iter().any(|seen| seen == path) {
                unique.push(path.to_owned());
            }
        }
        unique
    });
    unless_empty(NotificationsConfig {
        silenced: boolean(raw, "silenced"),
        notify_on_needs_input: boolean(raw, "notifyOnNeedsInput"),
        notify_on_turn_finished: boolean(raw, "notifyOnTurnFinished"),
        play_sound: boolean(raw, "playSound"),
        sound_name: string(raw, "soundName")
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty()),
        show_dock_badge: boolean(raw, "showDockBadge"),
        muted_worktree_paths: muted,
    })
}

fn normalize_pr_defaults(raw: &Map<String, Value>) -> Option<PrDefaultsConfig> {
    let config = PrDefaultsConfig {
        auto_fix: boolean(raw, "autoFix"),
        merge_when_ready: boolean(raw, "mergeWhenReady"),
        auto_archive: boolean(raw, "autoArchive"),
        since: non_empty_string(raw, "since"),
    };
    unless_empty(config)
}

/// Build a config from parsed JSON, taking each well-formed field and
/// falling back to the default for the rest.
pub fn normalize_config(raw: &Value) -> AppConfig {
    let mut config = AppConfig::default();
    let Some(raw) = raw.as_object() else {
        return config;
    };

    // `workspaceRoot` is what the setting was called before worktrees were.
    // It comes first: Tempest saves both alike, so where they differ an older
    // build, which knows only the old name, changed it since.
    let root = |key| string(raw, key).filter(|root: &String| !root.trim().is_empty());
    if let Some(root) = root("workspaceRoot").or_else(|| root("worktreeRoot")) {
        config.worktree_root = root;
    }
    if let Some(args) = string_array(raw, "claudeArgs") {
        config.claude_args = args;
    }
    config.jj_path = string(raw, "jjPath");
    config.git_path = string(raw, "gitPath");
    config.claude_path = string(raw, "claudePath");
    config.gh_path = string(raw, "ghPath");
    config.pi_path = string(raw, "piPath");
    config.codex_path = string(raw, "codexPath");
    config.antigravity_path = string(raw, "antigravityPath");
    config.vibe_path = string(raw, "vibePath");
    config.omlx_path = string(raw, "omlxPath");
    config.pi_args = string_array(raw, "piArgs");
    config.codex_args = string_array(raw, "codexArgs");
    config.antigravity_args = string_array(raw, "antigravityArgs");
    config.vibe_args = string_array(raw, "vibeArgs");
    config.omlx_args = string_array(raw, "omlxArgs");
    config.omlx = section(raw, "omlx").and_then(normalize_omlx);
    config.claude_env_var_names = string_array(raw, "claudeEnvVarNames");
    config.pi_env_var_names = string_array(raw, "piEnvVarNames");
    config.codex_env_var_names = string_array(raw, "codexEnvVarNames");
    config.antigravity_env_var_names = string_array(raw, "antigravityEnvVarNames");
    config.vibe_env_var_names = string_array(raw, "vibeEnvVarNames");
    config.editor = string(raw, "editor");

    let pane_kind = raw
        .get("defaultPaneKind")
        .and_then(|kind| serde_json::from_value::<PaneTabKind>(kind.clone()).ok())
        .filter(|kind| PaneTabKind::DEFAULT_WORKTREE_KINDS.contains(kind));
    if pane_kind.is_some() {
        config.default_pane_kind = pane_kind;
    }

    config.monaco_vim_mode = boolean(raw, "monacoVimMode");
    config.theme = match raw.get("theme").and_then(Value::as_str) {
        Some("dark") => Some(Theme::Dark),
        Some("light") => Some(Theme::Light),
        _ => None,
    };
    config.mcp_tools = section(raw, "mcpTools").and_then(normalize_mcp_tools);
    config.browser_automation =
        section(raw, "browserAutomation").and_then(normalize_browser_automation);
    config.computer_use = section(raw, "computerUse").and_then(normalize_computer_use);
    config.keybindings = section(raw, "keybindings").map(normalize_keybindings);
    config.lsp_disabled = boolean(raw, "lspDisabled");
    config.subscription_quotas_disabled = boolean(raw, "subscriptionQuotasDisabled");
    config.sessions_on_quit = match raw.get("sessionsOnQuit").and_then(Value::as_str) {
        Some("keep") => Some(SessionsOnQuit::Keep),
        Some("stop") => Some(SessionsOnQuit::Stop),
        _ => None,
    };
    config.formatting = raw.get("formatting").and_then(normalize_formatting);
    config.editor_save_actions =
        raw.get("editorSaveActions").and_then(normalize_editor_save_actions);
    config.performance_logging =
        section(raw, "performanceLogging").and_then(normalize_performance_logging);
    config.review_telemetry = section(raw, "reviewTelemetry").and_then(normalize_review_telemetry);
    config.notifications = section(raw, "notifications").and_then(normalize_notifications);
    config.check_for_updates = boolean(raw, "checkForUpdates");
    config.install_updates_on_quit = boolean(raw, "installUpdatesOnQuit");
    config.pr_guide_prebuild = boolean(raw, "prGuidePrebuild");
    config.pr_review_ignored_repos =
        raw.get("prReviewIgnoredRepos").and_then(Value::as_array).map(|items| {
            let mut unique: Vec<String> = Vec::new();
            for slug in items.iter().filter_map(Value::as_str).map(str::trim) {
                if crate::pr::review::repo_key(slug).is_some()
                    && !unique.iter().any(|seen| seen.eq_ignore_ascii_case(slug))
                {
                    unique.push(slug.to_owned());
                }
            }
            unique
        });
    config.pr_review_recent_only = boolean(raw, "prReviewRecentOnly");
    config.pr_triage = raw
        .get("prTriage")
        .and_then(|value| {
            serde_json::from_value::<crate::pr::triage::PrTriageConfig>(value.clone()).ok()
        })
        .and_then(crate::pr::triage::PrTriageConfig::normalized);
    config.pr_auto_review = raw
        .get("prAutoReview")
        .and_then(|value| serde_json::from_value::<PrAutoReviewConfig>(value.clone()).ok())
        .and_then(PrAutoReviewConfig::normalized);
    config.max_concurrent_agents = raw
        .get("maxConcurrentAgents")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n >= 1);
    config.worktree_include_disabled = boolean(raw, "worktreeIncludeDisabled");
    config.worktree_order =
        raw.get("worktreeOrder").and_then(Value::as_str).and_then(WorktreeOrder::from_key);
    config.pr_defaults = section(raw, "prDefaults").and_then(normalize_pr_defaults);
    config.change_review =
        raw.get("changeReview").and_then(Value::as_str).and_then(ChangeReviewMode::from_key);
    config.change_review_second_opinion = boolean(raw, "changeReviewSecondOpinion");
    config.change_review_backend = raw
        .get("changeReviewBackend")
        .and_then(Value::as_str)
        .and_then(ChangeReviewBackend::from_key);
    let raw_local_omlx = section(raw, "changeReviewLocalOmlx");
    let raw_invalid_endpoint = raw_local_omlx.and_then(|obj| obj.get("endpoint")).and_then(|val| {
        let invalid = match val.as_str() {
            Some(s) if s.trim().is_empty() => false,
            Some(s) => normalize_loopback_http_endpoint(s).is_none(),
            None => !val.is_null(),
        };
        invalid.then(|| redact_invalid_endpoint_userinfo(val))
    });
    config.change_review_local_omlx_endpoint_invalid = raw_invalid_endpoint.is_some();
    config.change_review_local_omlx_raw_invalid_endpoint = raw_invalid_endpoint;
    // Capture legacy `apiKey` even when `endpoint` is invalid so fixing the
    // endpoint migrates the credential instead of discarding it (F8). Local
    // reviews still refuse invalid endpoints before reading any credentials.
    config.legacy_change_review_local_omlx_api_key = raw_local_omlx
        .and_then(|obj| string(obj, "apiKey"))
        .map(|k| k.trim().to_owned())
        .filter(|k| !k.is_empty() && !k.chars().any(char::is_control));
    config.change_review_local_omlx = raw_local_omlx.and_then(normalize_change_review_local_omlx);
    config.placement =
        raw.get("placement").and_then(|value| serde_json::from_value(value.clone()).ok());
    config.auto_pickup_disabled = boolean(raw, "autoPickupDisabled");
    config.linear_auto_pickup_instructions = string(raw, "linearAutoPickupInstructions")
        .as_deref()
        .and_then(crate::issue::sanitize_instructions);
    config.ptrack_auto_pickup_instructions = string(raw, "ptrackAutoPickupInstructions")
        .as_deref()
        .and_then(crate::issue::sanitize_instructions);

    config.unknown = raw
        .iter()
        .filter(|(key, _)| !KNOWN_KEYS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    config
}

/// Keep the strings from a parsed `repos.json`.
pub fn normalize_repo_paths(raw: &Value) -> Vec<String> {
    raw.as_array()
        .map(|items| items.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

impl AppConfig {
    fn from_json_value(raw: &Value) -> AppConfig {
        let mut config = normalize_config(raw);
        let names_root = ["worktreeRoot", "workspaceRoot"].iter().any(|key| {
            raw.get(key).and_then(Value::as_str).is_some_and(|root| !root.trim().is_empty())
        });
        if !names_root {
            config.worktree_root = default_worktree_root(&home_dir());
        }
        config
    }

    /// Load from a file. Missing or unparseable means defaults.
    pub fn load_from(path: &Path) -> AppConfig {
        match read_json(path) {
            Some(raw) => Self::from_json_value(&raw),
            None => {
                // Where the file names no folder. Checked here, where the disk is
                // already being read, and not in `Default`, which the main thread uses.
                AppConfig {
                    worktree_root: default_worktree_root(&home_dir()),
                    ..Default::default()
                }
            }
        }
    }

    /// Strictly load from a file, returning an error if the file cannot be read
    /// or contains invalid JSON instead of substituting defaults.
    pub fn try_load_from(path: &Path) -> std::io::Result<AppConfig> {
        let bytes = std::fs::read(path)?;
        let raw: Value = serde_json::from_slice(&bytes)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        Ok(Self::from_json_value(&raw))
    }

    pub fn load(paths: &Paths) -> AppConfig {
        Self::load_from(&paths.config_file())
    }

    pub fn save(&self, paths: &Paths) -> std::io::Result<()> {
        let _lock = acquire_config_lock(paths)?;
        self.save_unlocked(paths)
    }

    fn save_unlocked(&self, paths: &Paths) -> std::io::Result<()> {
        // Force mode 0600 on Unix whenever an unmigrated legacy plaintext key
        // is being written back, and otherwise preserve any existing restricted
        // file permissions on `config.json` (F4/F7).
        let force_mode = self.legacy_change_review_local_omlx_api_key.as_ref().map(|_| 0o600);
        super::write_atomic_with_mode(
            &paths.config_file(),
            &to_pretty_json(&self.on_disk()),
            force_mode,
        )
    }

    /// Atomically load `config.json`, apply `mutator`, and write it back under
    /// an exclusive advisory file lock (`config.json.lock`) so concurrent CLI
    /// and app updates serialize instead of clobbering each other.
    ///
    /// `mutator` returns `Ok((changed, value))`; the file is written only when
    /// `changed` is `true`.
    pub fn update_locked<T, E>(
        paths: &Paths,
        mutator: impl FnOnce(&mut AppConfig) -> Result<(bool, T), E>,
    ) -> Result<(AppConfig, T), E>
    where
        E: From<std::io::Error>,
    {
        let _lock = acquire_config_lock(paths)?;
        let mut config = Self::load(paths);
        let (changed, out) = mutator(&mut config)?;
        if changed {
            config.save_unlocked(paths)?;
        }
        Ok((config, out))
    }

    /// The settings as they are saved: with `workspaceRoot` and
    /// `mutedWorkspacePaths` beside `worktreeRoot` and `mutedWorktreePaths`,
    /// their names before worktrees were called that, for tempest2 and older
    /// builds, which share the file.
    pub fn on_disk(&self) -> Value {
        let mut saved = serde_json::to_value(self).expect("config types serialize to JSON");
        saved["workspaceRoot"] = Value::String(self.worktree_root.clone());
        if let Some(muted) = saved.pointer("/notifications/mutedWorktreePaths").cloned() {
            saved["notifications"]["mutedWorkspacePaths"] = muted;
        }
        // Preserve a rejected invalid endpoint across unrelated saves so saving
        // another field (such as model or theme) never silently clears the
        // rejection and falls back to default port 8989 (F18/F21). Any URL
        // userinfo was already redacted during normalization (F9).
        if self.change_review_local_omlx_endpoint_invalid
            && let Some(raw_ep) = &self.change_review_local_omlx_raw_invalid_endpoint
            && let Some(root) = saved.as_object_mut()
        {
            let local = root
                .entry("changeReviewLocalOmlx".to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(local_obj) = local.as_object_mut() {
                local_obj.insert("endpoint".to_owned(), redact_invalid_endpoint_userinfo(raw_ep));
            }
        }
        // Preserve an unmigrated legacy `apiKey` across unrelated saves until
        // Keychain migration succeeds and explicitly clears it (F17).
        if let Some(legacy_key) = &self.legacy_change_review_local_omlx_api_key
            && let Some(root) = saved.as_object_mut()
        {
            let local = root
                .entry("changeReviewLocalOmlx".to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(local_obj) = local.as_object_mut() {
                local_obj.insert("apiKey".to_owned(), Value::String(legacy_key.clone()));
            }
        }
        saved
    }
}

/// The repositories the user has added, in sidebar order.
pub fn load_repo_paths(paths: &Paths) -> Vec<String> {
    read_json(&paths.repos_file()).map(|raw| normalize_repo_paths(&raw)).unwrap_or_default()
}

pub fn save_repo_paths(paths: &Paths, repos: &[String]) -> std::io::Result<()> {
    write_atomic(&paths.repos_file(), &to_pretty_json(&repos))
}

/// Copy a `config.json` file while stripping any legacy plaintext
/// `changeReviewLocalOmlx.apiKey` field and preserving the source file's
/// permissions so first-launch copies and backups never duplicate plaintext
/// credentials or widen file modes (F22/F7/F8/F11/F12).
///
/// Fails closed with `ErrorKind::InvalidData` when the source file is not a
/// valid JSON object so malformed configs containing credentials are never
/// copied verbatim.
pub fn copy_config_scrubbed(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::io::Read;
    // Open once and read both metadata and contents from the same file
    // descriptor so concurrent atomic replacements cannot pair one file's
    // bytes with another file's permissions (F2).
    let mut src_file = std::fs::File::open(src)?;
    let src_perms = src_file.metadata()?.permissions();
    let mut bytes = Vec::new();
    src_file.read_to_end(&mut bytes)?;
    let mut value = serde_json::from_slice::<Value>(&bytes).map_err(|err| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("refusing to copy unparseable config.json: {err}"),
        )
    })?;
    if !value.is_object() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "refusing to copy non-object config.json",
        ));
    }
    if let Some(local) = value.get_mut("changeReviewLocalOmlx").and_then(Value::as_object_mut) {
        local.remove("apiKey");
        // Also redact credentials embedded in a rejected endpoint URL (F9).
        if let Some(ep) = local.get_mut("endpoint") {
            let is_invalid = match ep.as_str() {
                Some(s) if s.trim().is_empty() => false,
                Some(s) => normalize_loopback_http_endpoint(s).is_none(),
                None => !ep.is_null(),
            };
            if is_invalid {
                *ep = redact_invalid_endpoint_userinfo(ep);
            }
        }
    }
    // Always re-serialize the parsed Value so duplicate JSON sections (such as
    // an earlier `changeReviewLocalOmlx` block holding `apiKey`) cannot
    // survive in the copied bytes (F7).
    let out_bytes = to_pretty_json(&value);

    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    static COPIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = COPIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut temporary = dst.as_os_str().to_owned();
    temporary.push(format!(".tmp-copy-{}-{seq}", std::process::id()));
    let write_res: std::io::Result<()> = (|| {
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mode = src_perms.mode() & 0o777;
            // Start strictly private (0600) while writing, then fchmod to the
            // exact source mode before rename so private configs never pass
            // through a world-readable window and read-only sources still copy.
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)?;
            file.write_all(&out_bytes)?;
            file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&temporary, &out_bytes)?;
            let _ = std::fs::set_permissions(&temporary, src_perms);
        }
        std::fs::rename(&temporary, dst)
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    write_res
}

#[cfg(unix)]
struct ConfigLockGuard {
    _file: std::fs::File,
}

#[cfg(not(unix))]
struct ConfigLockGuard {
    _guard: std::sync::MutexGuard<'static, ()>,
}

/// Acquire an exclusive advisory lock for `config.json` across threads and
/// processes using `config.json.lock` (`O_NOFOLLOW`, `0600`, `flock(LOCK_EX)`).
fn acquire_config_lock(paths: &Paths) -> std::io::Result<ConfigLockGuard> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;

        std::fs::create_dir_all(paths.root())?;
        let lock_path = paths.root().join("config.json.lock");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&lock_path)?;
        loop {
            // SAFETY: `file` holds an open file descriptor for the lock file.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc == 0 {
                return Ok(ConfigLockGuard { _file: file });
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }
    }
    #[cfg(not(unix))]
    {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        let guard = LOCK
            .get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Ok(ConfigLockGuard { _guard: guard })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn falls_back_to_defaults_when_required_fields_are_invalid() {
        let normalized = normalize_config(&json!({ "worktreeRoot": 123, "claudeArgs": null }));
        assert_eq!(normalized, AppConfig::default());
        assert_eq!(normalize_config(&json!("nonsense")), AppConfig::default());
    }

    #[test]
    fn settings_from_before_the_rename_to_worktrees_are_still_read() {
        let old = normalize_config(&json!({
            "workspaceRoot": "/tmp/old",
            "notifications": { "mutedWorkspacePaths": ["/ws/a"] },
        }));
        assert_eq!(old.worktree_root, "/tmp/old");
        assert_eq!(
            old.notifications.as_ref().unwrap().muted_worktree_paths,
            Some(vec!["/ws/a".into()])
        );
        // Saved under both names, for tempest2 and older builds.
        let saved = old.on_disk();
        assert_eq!(
            (&saved["worktreeRoot"], &saved["workspaceRoot"]),
            (&json!("/tmp/old"), &json!("/tmp/old"))
        );
        assert_eq!(saved["notifications"]["mutedWorktreePaths"], json!(["/ws/a"]));
        assert_eq!(saved["notifications"]["mutedWorkspacePaths"], json!(["/ws/a"]));
        assert_eq!(normalize_config(&saved), old, "what is saved reads back the same");

        // Where they differ, an older build changed the old name since.
        let both = normalize_config(&json!({ "worktreeRoot": "/new", "workspaceRoot": "/old" }));
        assert_eq!(both.worktree_root, "/old");
        let muted = normalize_config(&json!({ "notifications": {
            "mutedWorktreePaths": ["/stale"], "mutedWorkspacePaths": ["/ws/b"],
        } }));
        assert_eq!(muted.notifications.unwrap().muted_worktree_paths, Some(vec!["/ws/b".into()]));
    }

    #[test]
    fn a_folder_the_file_names_is_kept_even_if_it_is_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.json");
        let chosen = AppConfig::default().worktree_root;
        std::fs::write(&file, json!({ "worktreeRoot": &chosen }).to_string()).unwrap();
        assert_eq!(AppConfig::load_from(&file).worktree_root, chosen);
    }

    #[test]
    fn the_default_worktree_root_keeps_an_existing_workspaces_folder() {
        let home = tempfile::tempdir().unwrap();
        let at = |path: &str| home.path().join(path).to_string_lossy().into_owned();
        assert_eq!(default_worktree_root(home.path()), at("tempest/worktrees"));
        std::fs::create_dir_all(home.path().join("tempest/workspaces")).unwrap();
        assert_eq!(default_worktree_root(home.path()), at("tempest/workspaces"));
        std::fs::create_dir_all(home.path().join("tempest/worktrees")).unwrap();
        assert_eq!(default_worktree_root(home.path()), at("tempest/worktrees"));
    }

    #[test]
    fn keeps_valid_values_and_drops_invalid_optional_values() {
        let normalized = normalize_config(&json!({
            "worktreeRoot": "/tmp/worktrees",
            "claudeArgs": ["--foo"],
            "jjPath": "/opt/homebrew/bin/jj",
            "piArgs": ["--session", "abc"],
            "theme": "light",
            "monacoVimMode": true,
            "mcpTools": { "showWebpage": true, "agentControl": false, "showMarkdown": "not-a-bool" },
            "editor": "nvim",
            "gitPath": 123,
            "piPath": null,
            "codexArgs": ["ok", 5],
            "sessionsOnQuit": "sometimes",
        }));
        assert_eq!(normalized.worktree_root, "/tmp/worktrees");
        assert_eq!(normalized.claude_args, ["--foo"]);
        assert_eq!(normalized.jj_path.as_deref(), Some("/opt/homebrew/bin/jj"));
        assert_eq!(normalized.pi_args, Some(vec!["--session".to_owned(), "abc".to_owned()]));
        assert_eq!(normalized.theme, Some(Theme::Light));
        assert_eq!(normalized.monaco_vim_mode, Some(true));
        assert_eq!(
            normalized.mcp_tools,
            Some(McpToolConfig {
                show_webpage: Some(true),
                agent_control: Some(false),
                ..Default::default()
            })
        );
        assert_eq!(normalized.editor.as_deref(), Some("nvim"));
        assert_eq!(normalized.git_path, None);
        assert_eq!(normalized.pi_path, None);
        assert_eq!(normalized.codex_args, None);
        assert_eq!(normalized.sessions_on_quit, None);
    }

    #[test]
    fn pr_review_scope_round_trips() {
        let normalized = normalize_config(&json!({
            "prReviewIgnoredRepos": ["acme/web", " ACME/Web ", "nope", 5, "o/api", "https://github.com/a/b"],
            "prReviewRecentOnly": true,
        }));
        assert_eq!(
            normalized.pr_review_ignored_repos,
            Some(vec!["acme/web".to_owned(), "o/api".to_owned()])
        );
        assert_eq!(normalized.pr_review_recent_only, Some(true));
        let saved = normalized.on_disk();
        assert_eq!(saved["prReviewIgnoredRepos"], json!(["acme/web", "o/api"]));
        assert_eq!(saved["prReviewRecentOnly"], json!(true));
        assert!(normalize_config(&saved).unknown.is_empty());
    }

    #[test]
    fn preserves_valid_default_pane_kinds_and_drops_invalid_values() {
        let kind =
            |value: &str| normalize_config(&json!({ "defaultPaneKind": value })).default_pane_kind;
        assert_eq!(kind("codex"), Some(PaneTabKind::Codex));
        assert_eq!(kind("editor"), AppConfig::default().default_pane_kind);
        assert_eq!(kind("nonsense"), AppConfig::default().default_pane_kind);
    }

    #[test]
    fn preserves_a_well_formed_formatting_block() {
        let normalized = normalize_config(&json!({
            "formatting": {
                "formatOnSave": true,
                "defaultFormatter": "prettier",
                "timeoutMs": 4000,
                "languages": { "python": { "defaultFormatter": "ruff" } },
            },
        }));
        let python = LanguageFormattingConfig {
            default_formatter: Some("ruff".into()),
            ..Default::default()
        };
        assert_eq!(
            normalized.formatting,
            Some(FormattingConfig {
                format_on_save: Some(true),
                default_formatter: Some("prettier".into()),
                timeout_ms: Some(4000.),
                languages: Some(BTreeMap::from([("python".to_owned(), python)])),
                ..Default::default()
            })
        );
    }

    #[test]
    fn drops_malformed_formatting_fields_and_empty_language_entries() {
        let normalized = normalize_config(&json!({
            "formatting": {
                "formatOnSave": "yes",
                "timeoutMs": -1,
                "defaultFormatter": "",
                "languages": {
                    "typescript": { "formatOnSave": 5 },
                    "python": { "defaultFormatter": "ruff" },
                },
            },
        }));
        let formatting = normalized.formatting.expect("the python entry survives");
        assert_eq!(formatting.format_on_save, None);
        assert_eq!(formatting.timeout_ms, None);
        assert_eq!(formatting.default_formatter, None);
        assert_eq!(formatting.languages.unwrap().keys().collect::<Vec<_>>(), ["python"]);

        let junk = normalize_config(&json!({ "formatting": { "junk": 123 } }));
        assert_eq!(junk.formatting, None);
    }

    #[test]
    fn normalizes_editor_save_actions_independently() {
        let normalized = normalize_config(&json!({
            "editorSaveActions": { "trimTrailingWhitespace": true, "insertFinalNewline": "x" },
        }));
        assert_eq!(
            normalized.editor_save_actions,
            Some(EditorSaveActionsConfig {
                trim_trailing_whitespace: Some(true),
                insert_final_newline: None
            })
        );
    }

    #[test]
    fn performance_logging_rounds_and_rejects_bad_values() {
        let normalized = normalize_config(&json!({
            "performanceLogging": {
                "enabled": true,
                "slowTaskThresholdMs": 750.4,
                "eventLoopLagThresholdMs": 250.6,
            },
        }));
        assert_eq!(
            normalized.performance_logging,
            Some(PerformanceLoggingConfig {
                enabled: Some(true),
                slow_task_threshold_ms: Some(750),
                event_loop_lag_threshold_ms: Some(251),
            })
        );
        let malformed = normalize_config(&json!({
            "performanceLogging": { "enabled": "yes", "slowTaskThresholdMs": -1 },
        }));
        assert_eq!(malformed.performance_logging, None);
    }

    #[test]
    fn review_telemetry_is_opt_in_and_round_trips() {
        let mut config = AppConfig::default();
        assert!(!config.review_telemetry_enabled());

        config.set_review_telemetry_enabled(true);
        assert!(config.review_telemetry_enabled());
        let disk = config.on_disk();
        assert_eq!(disk["reviewTelemetry"], json!({ "enabled": true }));
        assert_eq!(normalize_config(&disk), config);

        config.set_review_telemetry_enabled(false);
        assert!(!config.review_telemetry_enabled());
        assert_eq!(config.on_disk()["reviewTelemetry"], json!({ "enabled": false }));

        let malformed = normalize_config(&json!({
            "reviewTelemetry": { "enabled": "yes" },
        }));
        assert_eq!(malformed.review_telemetry, None);
        assert!(!malformed.review_telemetry_enabled());
    }

    #[test]
    fn performance_logging_defaults_clamp_and_round_trip() {
        let defaults = PerformanceLoggingConfig::resolve(None);
        assert!(!defaults.enabled);
        assert_eq!(defaults.slow_task_threshold_ms, DEFAULT_SLOW_TASK_THRESHOLD_MS);
        assert_eq!(defaults.event_loop_lag_threshold_ms, DEFAULT_EVENT_LOOP_LAG_THRESHOLD_MS);
        assert!(defaults.thresholds_are_default());

        assert_eq!(PerformanceLoggingConfig::clamp_threshold_ms(-50.0, 500), 0);
        assert_eq!(PerformanceLoggingConfig::clamp_threshold_ms(99_999.0, 500), 60_000);
        assert_eq!(PerformanceLoggingConfig::clamp_threshold_ms(f64::NAN, 500), 500);
        assert_eq!(PerformanceLoggingConfig::clamp_threshold_ms(750.6, 500), 751);

        let mut config = AppConfig::default();
        config.set_performance_logging_enabled(true);
        config.set_slow_task_threshold_ms(1250.0);
        config.set_event_loop_lag_threshold_ms(350.0);
        let disk = config.on_disk();
        assert_eq!(
            disk["performanceLogging"],
            json!({
                "enabled": true,
                "slowTaskThresholdMs": 1250,
                "eventLoopLagThresholdMs": 350,
            })
        );
        assert_eq!(normalize_config(&disk), config);
        assert!(
            !PerformanceLoggingConfig::resolve(config.performance_logging.as_ref())
                .thresholds_are_default()
        );

        config.reset_performance_logging_thresholds();
        assert_eq!(
            config.on_disk()["performanceLogging"],
            json!({
                "enabled": true,
                "slowTaskThresholdMs": 500,
                "eventLoopLagThresholdMs": 200,
            })
        );
        assert!(
            PerformanceLoggingConfig::resolve(config.performance_logging.as_ref())
                .thresholds_are_default()
        );
    }

    #[test]
    fn repo_paths_keep_only_strings() {
        assert!(normalize_repo_paths(&json!({})).is_empty());
        assert_eq!(
            normalize_repo_paths(&json!(["/repo/a", 123, null, "/repo/b"])),
            ["/repo/a", "/repo/b"]
        );
    }

    #[test]
    fn subscription_quotas_flag_must_be_boolean() {
        let flag = |value: Value| {
            normalize_config(&json!({ "subscriptionQuotasDisabled": value }))
                .subscription_quotas_disabled
        };
        assert_eq!(flag(json!(true)), Some(true));
        assert_eq!(flag(json!(false)), Some(false));
        assert_eq!(flag(json!("yes")), None);
    }

    #[test]
    fn change_review_is_when_asked_unless_the_file_says_otherwise() {
        let read = |raw: Value| normalize_config(&raw).change_review;
        assert_eq!(read(json!({})), None);
        assert_eq!(read(json!({ "changeReview": "sometimes" })), None);
        assert_eq!(read(json!({ "changeReview": true })), None);
        assert_eq!(ChangeReviewMode::default(), ChangeReviewMode::WhenAsked);
        for mode in ChangeReviewMode::ALL {
            let config = normalize_config(&json!({ "changeReview": mode.key() }));
            assert_eq!(config.change_review, Some(mode));
            // Written back as it was read.
            let written = serde_json::to_value(&config).unwrap();
            assert_eq!(written["changeReview"], mode.key());
        }
    }

    #[test]
    fn change_review_second_opinion_is_off_by_default_and_round_trips() {
        let mut config = AppConfig::default();
        assert!(!config.change_review_second_opinion_enabled());
        assert_eq!(config.change_review_second_opinion, None);

        config.set_change_review_second_opinion_enabled(true);
        assert!(config.change_review_second_opinion_enabled());
        let saved = serde_json::to_value(&config).unwrap();
        assert_eq!(saved["changeReviewSecondOpinion"], json!(true));
        let reloaded = normalize_config(&saved);
        assert!(reloaded.change_review_second_opinion_enabled());

        config.set_change_review_second_opinion_enabled(false);
        assert!(!config.change_review_second_opinion_enabled());
        let saved = serde_json::to_value(&config).unwrap();
        assert_eq!(saved["changeReviewSecondOpinion"], json!(false));
        assert!(!normalize_config(&saved).change_review_second_opinion_enabled());

        let malformed = normalize_config(&json!({ "changeReviewSecondOpinion": "yes" }));
        assert_eq!(malformed.change_review_second_opinion, None);
        assert!(!malformed.change_review_second_opinion_enabled());
    }

    #[test]
    fn change_review_backend_defaults_to_paid_and_round_trips() {
        let mut config = AppConfig::default();
        assert_eq!(config.change_review_backend(), ChangeReviewBackend::Paid);
        assert_eq!(config.change_review_backend, None);
        assert_eq!(config.change_review_local_omlx_endpoint(), DEFAULT_CHANGE_REVIEW_OMLX_ENDPOINT);
        assert_eq!(config.change_review_local_omlx_model(), DEFAULT_CHANGE_REVIEW_OMLX_MODEL);

        config.set_change_review_backend(ChangeReviewBackend::LocalOmlx);
        config.change_review_local_omlx = ChangeReviewLocalOmlxConfig {
            endpoint: Some("http://127.0.0.1:9001/".into()),
            model: Some(" Qwen4-35B-A3B-8bit ".into()),
        }
        .normalized();
        let saved = serde_json::to_value(&config).unwrap();
        assert_eq!(saved["changeReviewBackend"], json!("localOmlx"));
        assert_eq!(
            saved["changeReviewLocalOmlx"],
            json!({
                "endpoint": "http://127.0.0.1:9001",
                "model": "Qwen4-35B-A3B-8bit",
            })
        );
        let reloaded = normalize_config(&saved);
        assert_eq!(reloaded.change_review_backend(), ChangeReviewBackend::LocalOmlx);
        assert_eq!(reloaded.change_review_local_omlx_endpoint(), "http://127.0.0.1:9001");
        assert_eq!(reloaded.change_review_local_omlx_model(), "Qwen4-35B-A3B-8bit");
        assert!(!reloaded.unknown.contains_key("changeReviewBackend"));
        assert!(!reloaded.unknown.contains_key("changeReviewLocalOmlx"));

        // Toggling back to Paid persists cleanly.
        config.set_change_review_backend(ChangeReviewBackend::Paid);
        let saved_paid = serde_json::to_value(&config).unwrap();
        assert_eq!(saved_paid["changeReviewBackend"], json!("paid"));
        assert_eq!(
            normalize_config(&saved_paid).change_review_backend(),
            ChangeReviewBackend::Paid
        );

        // Non-loopback, https, path, userinfo, and invalid values are rejected.
        assert_eq!(
            normalize_loopback_http_endpoint("http://localhost:8989/").as_deref(),
            Some("http://localhost:8989")
        );
        assert_eq!(
            normalize_loopback_http_endpoint("http://[::1]:8989").as_deref(),
            Some("http://[::1]:8989")
        );
        for bad in [
            "",
            "abcdefé",
            "http://é",
            "https://127.0.0.1:8989",
            "http://example.com:8989",
            "http://192.168.1.5:8989",
            "http://127.0.0.1:0",
            "http://127.0.0.1:8989/v1",
            "http://user:pass@127.0.0.1:8989",
            "http://127.0.0.1:8989?x=1",
            "http://127.0.0.1:8989#frag",
        ] {
            assert_eq!(normalize_loopback_http_endpoint(bad), None, "should reject {bad:?}");
        }
        let invalid = normalize_config(&json!({
            "changeReviewBackend": "magic",
            "changeReviewLocalOmlx": {
                "endpoint": "https://evil.example:8989",
                "model": "-bad-flag",
                "apiKey": "legacy-plaintext-key",
            }
        }));
        assert_eq!(invalid.change_review_backend, None);
        assert_eq!(invalid.change_review_local_omlx, None);
        assert!(invalid.change_review_local_omlx_endpoint_invalid());

        // F17: plaintext `apiKey` from legacy config.json is retained in memory
        // and preserved across unrelated saves until Keychain migration succeeds
        // and explicitly calls `clear_legacy_change_review_local_omlx_api_key`.
        let mut legacy = normalize_config(&json!({
            "changeReviewBackend": "localOmlx",
            "changeReviewLocalOmlx": {
                "endpoint": "http://127.0.0.1:9001",
                "model": "Qwen4-35B-A3B-8bit",
                "apiKey": "legacy-secret-should-survive-until-migrated",
            }
        }));
        assert!(!legacy.change_review_local_omlx_endpoint_invalid());
        assert_eq!(
            legacy.legacy_change_review_local_omlx_api_key.as_deref(),
            Some("legacy-secret-should-survive-until-migrated")
        );
        let preserved = legacy.on_disk();
        assert_eq!(
            preserved["changeReviewLocalOmlx"]["apiKey"],
            json!("legacy-secret-should-survive-until-migrated")
        );
        legacy.clear_legacy_change_review_local_omlx_api_key();
        let scrubbed = legacy.on_disk();
        assert!(scrubbed["changeReviewLocalOmlx"].get("apiKey").is_none());

        // F18 & F21 & F8: an invalid endpoint is preserved in `on_disk()` across
        // unrelated saves (e.g. model change or theme toggle) until explicitly
        // fixed or cleared, AND a legacy `apiKey` alongside an invalid endpoint
        // is still captured for migration when the user fixes the endpoint.
        let mut rejected = normalize_config(&json!({
            "changeReviewBackend": "localOmlx",
            "changeReviewLocalOmlx": {
                "endpoint": "https://localhost:9001",
                "model": "Q1",
                "apiKey": "preserved-when-invalid",
            }
        }));
        assert!(rejected.change_review_local_omlx_endpoint_invalid());
        assert_eq!(
            rejected.legacy_change_review_local_omlx_api_key.as_deref(),
            Some("preserved-when-invalid")
        );

        // F9: credentials embedded in a rejected endpoint URL are redacted
        // while keeping the invalid-endpoint rejection intact on reload.
        let cred_endpoint = normalize_config(&json!({
            "changeReviewBackend": "localOmlx",
            "changeReviewLocalOmlx": {
                "endpoint": "http://alice:demo-password@localhost:8989",
                "model": "Q1",
            }
        }));
        assert!(cred_endpoint.change_review_local_omlx_endpoint_invalid());
        let saved_cred = cred_endpoint.on_disk();
        let saved_ep_str = saved_cred["changeReviewLocalOmlx"]["endpoint"].as_str().unwrap();
        assert!(!saved_ep_str.contains("alice") && !saved_ep_str.contains("demo-password"));
        assert!(saved_ep_str.contains("[REDACTED]@localhost:8989"), "{saved_ep_str}");
        assert!(normalize_config(&saved_cred).change_review_local_omlx_endpoint_invalid());

        // F2: scheme-relative rejected endpoints (`//user:pass@host`) also redact userinfo.
        let scheme_rel = normalize_config(&json!({
            "changeReviewBackend": "localOmlx",
            "changeReviewLocalOmlx": {
                "endpoint": "//alice:demo-password@localhost:8989",
                "model": "Q1",
            }
        }));
        assert!(scheme_rel.change_review_local_omlx_endpoint_invalid());
        let saved_scheme_rel = scheme_rel.on_disk();
        let saved_sr_str = saved_scheme_rel["changeReviewLocalOmlx"]["endpoint"].as_str().unwrap();
        assert!(!saved_sr_str.contains("alice") && !saved_sr_str.contains("demo-password"));
        assert_eq!(saved_sr_str, "//[REDACTED]@localhost:8989");
        assert!(normalize_config(&saved_scheme_rel).change_review_local_omlx_endpoint_invalid());

        // F2: query-string credentials in a rejected endpoint are also redacted.
        let query_cred = normalize_config(&json!({
            "changeReviewBackend": "localOmlx",
            "changeReviewLocalOmlx": {
                "endpoint": "http://localhost:8989/?api_key=demo-private-key",
                "model": "Q1",
            }
        }));
        assert!(query_cred.change_review_local_omlx_endpoint_invalid());
        let saved_query = query_cred.on_disk();
        let saved_q_str = saved_query["changeReviewLocalOmlx"]["endpoint"].as_str().unwrap();
        assert!(!saved_q_str.contains("demo-private-key") && !saved_q_str.contains("api_key"));
        assert_eq!(saved_q_str, "http://localhost:8989/?[REDACTED]");
        assert!(normalize_config(&saved_query).change_review_local_omlx_endpoint_invalid());

        // F3/F2/F6: passwords containing unencoded `/`, `?`, `#`, `:/`, `://`
        // and mistyped schemes (`http:/alice:pw@localhost`) are also redacted while staying invalid.
        for bad_cred in [
            "http://alice:pa/ss@localhost:8989",
            "http://alice:p?w@localhost:8989",
            "http://alice:p#w@localhost:8989",
            "http:/alice:pw@localhost:8989",
            "//alice:p:/w@localhost:8989",
            "alice:pa:/ss@localhost:8989",
            "http:/alice:secret://suffix@localhost:8989",
        ] {
            let cfg = normalize_config(&json!({
                "changeReviewBackend": "localOmlx",
                "changeReviewLocalOmlx": { "endpoint": bad_cred }
            }));
            assert!(cfg.change_review_local_omlx_endpoint_invalid(), "{bad_cred}");
            let saved = cfg.on_disk();
            let ep = saved["changeReviewLocalOmlx"]["endpoint"].as_str().unwrap();
            assert!(
                !ep.contains("alice")
                    && !ep.contains("pa/ss")
                    && !ep.contains("pw")
                    && !ep.contains("secret")
                    && !ep.contains("suffix"),
                "{bad_cred} -> {ep}"
            );
            assert!(ep.contains("[REDACTED]@localhost:8989"), "{bad_cred} -> {ep}");
            assert!(normalize_config(&saved).change_review_local_omlx_endpoint_invalid());
        }

        // F1/F8: `@` inside a query string must NOT swallow `?` and leave trailing tokens unredacted.
        for query_with_at in [
            "http://localhost:8989/v1?user=me@example.com&api_key=SECRET",
            "http://localhost:8989/?email=a@example.test&token=demo-secret",
            "http://localhost:8989?email=a@example.test&token=demo-secret",
        ] {
            let cfg = normalize_config(&json!({
                "changeReviewBackend": "localOmlx",
                "changeReviewLocalOmlx": { "endpoint": query_with_at }
            }));
            assert!(cfg.change_review_local_omlx_endpoint_invalid(), "{query_with_at}");
            let saved = cfg.on_disk();
            let ep = saved["changeReviewLocalOmlx"]["endpoint"].as_str().unwrap();
            assert!(
                !ep.contains("SECRET")
                    && !ep.contains("demo-secret")
                    && !ep.contains("api_key")
                    && !ep.contains("example.com")
                    && !ep.contains("example.test"),
                "{query_with_at} -> {ep}"
            );
            assert!(ep.ends_with("?[REDACTED]"), "{query_with_at} -> {ep}");
            assert!(normalize_config(&saved).change_review_local_omlx_endpoint_invalid());
        }

        // F2/F5: passwords containing BOTH `/` and `?` or `#` must not leak the
        // username or password prefix before `?`/`#`.
        for slash_and_qf in [
            "http://alice:p/ss?word@localhost:8989",
            "http://alice:secret/part?rest@localhost:8989",
            "http://alice:se/cret#x@localhost:8989",
            "alice:p/w?x@localhost:8989",
        ] {
            let cfg = normalize_config(&json!({
                "changeReviewBackend": "localOmlx",
                "changeReviewLocalOmlx": { "endpoint": slash_and_qf }
            }));
            assert!(cfg.change_review_local_omlx_endpoint_invalid(), "{slash_and_qf}");
            let saved = cfg.on_disk();
            let ep = saved["changeReviewLocalOmlx"]["endpoint"].as_str().unwrap();
            assert!(
                !ep.contains("alice")
                    && !ep.contains("p/ss")
                    && !ep.contains("secret")
                    && !ep.contains("se/cret")
                    && !ep.contains("p/w"),
                "{slash_and_qf} -> {ep}"
            );
            assert!(normalize_config(&saved).change_review_local_omlx_endpoint_invalid());
        }

        // F5/F6: non-string rejected endpoints (arrays or objects containing
        // nested URLs or apiKeys) are replaced with a secret-free invalid sentinel.
        for non_string in [
            json!(["http://alice:password@localhost:8989"]),
            json!({"url": "http://alice:demo-password@localhost:8989", "apiKey": "demo-private-key"}),
        ] {
            let cfg = normalize_config(&json!({
                "changeReviewBackend": "localOmlx",
                "changeReviewLocalOmlx": { "endpoint": non_string }
            }));
            assert!(cfg.change_review_local_omlx_endpoint_invalid());
            let saved = cfg.on_disk();
            let serialized = saved.to_string();
            assert!(
                !serialized.contains("alice")
                    && !serialized.contains("password")
                    && !serialized.contains("demo-private-key"),
                "{serialized}"
            );
            assert_eq!(
                saved["changeReviewLocalOmlx"]["endpoint"],
                json!("[REDACTED-INVALID-ENDPOINT]")
            );
            assert!(normalize_config(&saved).change_review_local_omlx_endpoint_invalid());
        }

        // F4/F7: saving a config preserves 0600 mode and forces 0600 whenever
        // an unmigrated legacy apiKey is present on disk.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perm_dir = tempfile::tempdir().unwrap();
            let perm_paths = Paths::new(perm_dir.path());
            let cfg_with_key = normalize_config(&json!({
                "changeReviewBackend": "localOmlx",
                "changeReviewLocalOmlx": {
                    "endpoint": "http://127.0.0.1:8989",
                    "apiKey": "must-stay-private"
                }
            }));
            cfg_with_key.save(&perm_paths).unwrap();
            assert_eq!(
                std::fs::metadata(perm_paths.config_file()).unwrap().permissions().mode() & 0o777,
                0o600
            );
            // Subsequent save without legacy key still preserves existing 0600 mode.
            let mut plain = AppConfig::load(&perm_paths);
            plain.clear_legacy_change_review_local_omlx_api_key();
            plain.save(&perm_paths).unwrap();
            assert_eq!(
                std::fs::metadata(perm_paths.config_file()).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        rejected.change_review_local_omlx =
            ChangeReviewLocalOmlxConfig { endpoint: None, model: Some("Q2".into()) }.normalized();
        let saved_still_invalid = rejected.on_disk();
        assert_eq!(
            saved_still_invalid["changeReviewLocalOmlx"]["endpoint"],
            json!("https://localhost:9001")
        );
        assert_eq!(saved_still_invalid["changeReviewLocalOmlx"]["model"], json!("Q2"));
        let reloaded_invalid = normalize_config(&saved_still_invalid);
        assert!(reloaded_invalid.change_review_local_omlx_endpoint_invalid());

        // Clearing the invalid endpoint removes it from `on_disk()`.
        rejected.clear_invalid_change_review_local_omlx_endpoint();
        let saved_cleared = rejected.on_disk();
        assert!(saved_cleared["changeReviewLocalOmlx"].get("endpoint").is_none());
        assert!(!normalize_config(&saved_cleared).change_review_local_omlx_endpoint_invalid());

        // F22/F8/F11: copy_config_scrubbed strips legacy plaintext apiKey and
        // preserves source file permissions (e.g. 0600) when copying config.json.
        let scrub_dir = tempfile::tempdir().unwrap();
        let src = scrub_dir.path().join("src.json");
        let dst = scrub_dir.path().join("dst.json");
        std::fs::write(
            &src,
            json!({
                "changeReviewBackend": "localOmlx",
                "changeReviewLocalOmlx": {
                    "endpoint": "http://127.0.0.1:8989",
                    "apiKey": "plaintext-must-be-scrubbed"
                }
            })
            .to_string(),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        copy_config_scrubbed(&src, &dst).unwrap();
        let copied: Value = serde_json::from_str(&std::fs::read_to_string(&dst).unwrap()).unwrap();
        assert!(copied["changeReviewLocalOmlx"].get("apiKey").is_none());
        assert_eq!(copied["changeReviewLocalOmlx"]["endpoint"], json!("http://127.0.0.1:8989"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&dst).unwrap().permissions().mode() & 0o777, 0o600);
        }

        // F7/F12: unparseable config files are never copied verbatim with credentials intact.
        let broken_src = scrub_dir.path().join("broken.json");
        let broken_dst = scrub_dir.path().join("broken-dst.json");
        std::fs::write(&broken_src, r#"{"changeReviewLocalOmlx":{"apiKey":"truncated-secret""#)
            .unwrap();
        let err = copy_config_scrubbed(&broken_src, &broken_dst).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(!broken_dst.exists());

        // F7: duplicate config sections cannot smuggle a legacy apiKey into the copy.
        let dup_src = scrub_dir.path().join("dup.json");
        let dup_dst = scrub_dir.path().join("dup-dst.json");
        std::fs::write(
            &dup_src,
            r#"{"changeReviewLocalOmlx":{"apiKey":"dup-secret"},"changeReviewLocalOmlx":{"model":"Q1"}}"#,
        )
        .unwrap();
        copy_config_scrubbed(&dup_src, &dup_dst).unwrap();
        let dup_out = std::fs::read_to_string(&dup_dst).unwrap();
        assert!(!dup_out.contains("dup-secret") && !dup_out.contains("apiKey"), "{dup_out}");

        // F9: copy_config_scrubbed also redacts credentials embedded in a rejected endpoint URL.
        let cred_src = scrub_dir.path().join("cred.json");
        let cred_dst = scrub_dir.path().join("cred-dst.json");
        std::fs::write(
            &cred_src,
            json!({
                "changeReviewLocalOmlx": {
                    "endpoint": "http://alice:secret-pw@localhost:8989",
                    "model": "Q1"
                }
            })
            .to_string(),
        )
        .unwrap();
        copy_config_scrubbed(&cred_src, &cred_dst).unwrap();
        let cred_out = std::fs::read_to_string(&cred_dst).unwrap();
        assert!(!cred_out.contains("alice") && !cred_out.contains("secret-pw"), "{cred_out}");
        assert!(cred_out.contains("[REDACTED]@localhost:8989"), "{cred_out}");
    }

    #[test]
    fn update_locked_serializes_concurrent_writers_without_losing_fields() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().to_path_buf());
        AppConfig::default().save(&paths).unwrap();

        let p1 = paths.clone();
        let p2 = paths.clone();
        let t1 = std::thread::spawn(move || {
            for i in 0..10 {
                let port = 9100 + i;
                AppConfig::update_locked(&p1, |cfg| {
                    cfg.set_change_review_backend(ChangeReviewBackend::LocalOmlx);
                    let mut local = cfg.change_review_local_omlx.clone().unwrap_or_default();
                    local.endpoint = Some(format!("http://127.0.0.1:{port}"));
                    cfg.change_review_local_omlx = local.normalized();
                    Ok::<_, std::io::Error>((true, ()))
                })
                .unwrap();
            }
        });
        let t2 = std::thread::spawn(move || {
            for i in 0..10 {
                AppConfig::update_locked(&p2, |cfg| {
                    let mut local = cfg.change_review_local_omlx.clone().unwrap_or_default();
                    local.model = Some(format!("Qwen4-v{i}"));
                    cfg.change_review_local_omlx = local.normalized();
                    Ok::<_, std::io::Error>((true, ()))
                })
                .unwrap();
            }
        });
        t1.join().unwrap();
        t2.join().unwrap();

        let final_cfg = AppConfig::load(&paths);
        assert_eq!(final_cfg.change_review_backend(), ChangeReviewBackend::LocalOmlx);
        assert_eq!(final_cfg.change_review_local_omlx_endpoint(), "http://127.0.0.1:9109");
        assert_eq!(final_cfg.change_review_local_omlx_model(), "Qwen4-v9");
    }

    #[test]
    fn pr_defaults_are_read_and_written_back() {
        let raw = json!({ "prDefaults": {
            "autoFix": true, "mergeWhenReady": false, "autoArchive": "yes",
            "since": "2026-12-04T10:00:00.000Z",
        }});
        let config = normalize_config(&raw);
        let defaults = config.pr_defaults.clone().unwrap();
        assert_eq!(defaults.auto_fix, Some(true));
        assert_eq!(defaults.merge_when_ready, Some(false));
        assert_eq!(defaults.auto_archive, None);
        assert_eq!(defaults.since.as_deref(), Some("2026-12-04T10:00:00.000Z"));
        let saved = serde_json::to_value(&config).unwrap();
        assert_eq!(
            saved["prDefaults"],
            json!({ "autoFix": true, "mergeWhenReady": false, "since": "2026-12-04T10:00:00.000Z" })
        );
        assert!(config.unknown.is_empty());
        assert_eq!(normalize_config(&json!({ "prDefaults": {} })).pr_defaults, None);
    }

    #[test]
    fn notifications_are_normalized_and_muted_paths_deduplicated() {
        let normalized = normalize_config(&json!({
            "notifications": {
                "silenced": true,
                "notifyOnNeedsInput": true,
                "notifyOnTurnFinished": false,
                "playSound": true,
                "soundName": "Pop",
                "showDockBadge": false,
                "mutedWorktreePaths": ["/ws/a", "/ws/b", "/ws/a", 123, ""],
            },
        }));
        assert_eq!(
            normalized.notifications,
            Some(NotificationsConfig {
                silenced: Some(true),
                notify_on_needs_input: Some(true),
                notify_on_turn_finished: Some(false),
                play_sound: Some(true),
                sound_name: Some("Pop".into()),
                show_dock_badge: Some(false),
                muted_worktree_paths: Some(vec!["/ws/a".into(), "/ws/b".into()]),
            })
        );
        let malformed = normalize_config(&json!({
            "notifications": {
                "silenced": "yes",
                "playSound": 1,
                "soundName": "   ",
                "mutedWorktreePaths": "not-an-array",
            },
        }));
        assert_eq!(malformed.notifications, None);
    }

    #[test]
    fn notification_defaults_resolve() {
        let resolved = NotificationsConfig::resolve(None);
        assert!(!resolved.silenced && resolved.notify_on_needs_input && resolved.show_dock_badge);
        assert_eq!(resolved.sound_name, DEFAULT_NOTIFICATION_SOUND);
    }

    #[test]
    fn keybindings_keep_strokes_and_explicit_unbinds() {
        let normalized = normalize_config(&json!({
            "keybindings": {
                "palette.open": "cmd+shift+p",
                "chord": "cmd+k cmd+s",
                "unbound": null,
                "bad-type": 5,
                "bad-chars": "cmd+<script>",
                "blank": "  ",
            },
        }));
        let keybindings = normalized.keybindings.unwrap();
        assert_eq!(keybindings.len(), 3);
        assert_eq!(keybindings["palette.open"].as_deref(), Some("cmd+shift+p"));
        assert_eq!(keybindings["chord"].as_deref(), Some("cmd+k cmd+s"));
        assert_eq!(keybindings["unbound"], None);
    }

    #[test]
    fn mcp_is_enabled_unless_every_tool_is_off() {
        assert!(McpToolConfig::any_enabled(None));
        let all_off = McpToolConfig::all_disabled();
        assert!(!McpToolConfig::any_enabled(Some(&all_off)));
        let one_unset = McpToolConfig { agent_control: None, ..all_off.clone() };
        assert!(McpToolConfig::any_enabled(Some(&one_unset)));
        let browser_only = McpToolConfig { browser_control: Some(true), ..all_off };
        assert!(McpToolConfig::any_enabled(Some(&browser_only)));
    }

    #[test]
    fn computer_use_is_off_unless_the_settings_plainly_say_otherwise() {
        let read = |raw: Value| normalize_config(&json!({ "computerUse": raw })).computer_use;
        assert_eq!(read(json!({ "enabled": "yes", "apps": "all" })), None);
        let raw = json!({
            "enabled": true,
            "stopped": true,
            "apps": [{ "id": "a.b", "name": "B" }, { "id": "A.b" }, { "id": "" }, 7, { "id": "c.d" }],
        });
        let config = read(raw).unwrap();
        assert!(config.enabled && config.stopped);
        let app = |id: &str, name: &str| ApprovedApp { id: id.into(), name: name.into() };
        assert_eq!(config.apps, [app("a.b", "B"), app("c.d", "c.d")]);
        assert_eq!(read(serde_json::to_value(&config).unwrap()), Some(config));
    }

    #[test]
    fn normalizes_browser_automation_and_mcp_browser_flags() {
        let cfg = normalize_config(&json!({
            "mcpTools": {
                "browserControl": false,
                "browserEval": true
            },
            "browserAutomation": {
                "originPolicy": "localhost",
                "allowedOrigins": ["https://Staging.Example.com:443/app", "javascript:alert(1)", "https://staging.example.com"],
                "overlayColor": "#c4a7e7",
                "overlayAnimations": false,
                "evalOnRemoteOrigins": true
            }
        }));
        let mcp = cfg.mcp_tools.as_ref().unwrap();
        assert_eq!(mcp.browser_control, Some(false));
        assert_eq!(mcp.browser_eval, Some(true));
        let ba = cfg.browser_automation.as_ref().unwrap();
        assert_eq!(ba.origin_policy, Some(BrowserOriginPolicy::Localhost));
        assert_eq!(
            ba.allowed_origins.as_deref(),
            Some(&["https://staging.example.com".to_owned()][..])
        );
        assert_eq!(ba.overlay_color.as_deref(), Some("#c4a7e7"));
        assert_eq!(ba.overlay_animations, Some(false));
        assert_eq!(ba.eval_on_remote_origins, Some(true));
    }

    #[test]
    fn save_and_load_round_trip_and_keep_unknown_keys() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().join("nested"));
        let missing =
            AppConfig { worktree_root: default_worktree_root(&home_dir()), ..AppConfig::default() };
        assert_eq!(AppConfig::load(&paths), missing);

        let remote =
            json!({ "enabled": true, "port": 8080, "hostname": "127.0.0.1", "token": "t" });
        let mut config = normalize_config(&json!({
            "worktreeRoot": "/tmp/ws",
            "httpServer": remote,
            "somethingNewer": [1, 2, 3],
        }));
        config.theme = Some(Theme::Light);
        config.save(&paths).unwrap();

        let reloaded = AppConfig::load(&paths);
        assert_eq!(reloaded, config);
        assert_eq!(reloaded.unknown["httpServer"], remote);

        let on_disk = read_json(&paths.config_file()).unwrap();
        assert_eq!(on_disk["theme"], "light");
        assert_eq!(on_disk["defaultPaneKind"], "claude");
        assert_eq!(on_disk["somethingNewer"], json!([1, 2, 3]));
        assert!(on_disk.get("jjPath").is_none());

        std::fs::write(paths.config_file(), "{ not json").unwrap();
        assert_eq!(AppConfig::load(&paths), missing);
    }

    #[test]
    fn repo_paths_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        assert!(load_repo_paths(&paths).is_empty());
        save_repo_paths(&paths, &["/a".into(), "/b".into()]).unwrap();
        assert_eq!(load_repo_paths(&paths), ["/a", "/b"]);
    }

    #[test]
    fn worktree_order_round_trips_and_drops_invalid_values() {
        assert_eq!(normalize_config(&json!({})).worktree_order, None);
        assert_eq!(
            normalize_config(&json!({ "worktreeOrder": "created" })).worktree_order,
            Some(WorktreeOrder::Created)
        );
        assert_eq!(
            normalize_config(&json!({ "worktreeOrder": "lastModified" })).worktree_order,
            Some(WorktreeOrder::LastModified)
        );
        assert_eq!(
            normalize_config(&json!({ "worktreeOrder": "manual" })).worktree_order,
            Some(WorktreeOrder::Manual)
        );
        assert_eq!(normalize_config(&json!({ "worktreeOrder": "bogus" })).worktree_order, None);
        assert_eq!(normalize_config(&json!({ "worktreeOrder": 42 })).worktree_order, None);

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let config =
            AppConfig { worktree_order: Some(WorktreeOrder::LastModified), ..AppConfig::default() };
        config.save(&paths).unwrap();
        let on_disk = read_json(&paths.config_file()).unwrap();
        assert_eq!(on_disk["worktreeOrder"], "lastModified");
        assert_eq!(AppConfig::load(&paths).worktree_order, Some(WorktreeOrder::LastModified));
    }

    #[test]
    fn auto_pickup_is_on_until_switched_off_and_that_is_kept() {
        assert_eq!(AppConfig::default().auto_pickup_disabled, None);
        assert_eq!(
            normalize_config(&json!({ "autoPickupDisabled": "yes" })).auto_pickup_disabled,
            None
        );
        let off = normalize_config(&json!({ "autoPickupDisabled": true }));
        assert_eq!(off.auto_pickup_disabled, Some(true));
        assert_eq!(off.on_disk()["autoPickupDisabled"], json!(true));
        assert!(AppConfig::default().on_disk().get("autoPickupDisabled").is_none());
    }

    #[test]
    fn linear_auto_pickup_instructions_round_trip_and_trim_empty() {
        assert_eq!(normalize_config(&json!({})).linear_auto_pickup_instructions, None);
        assert_eq!(
            normalize_config(&json!({ "linearAutoPickupInstructions": "   \n\t  " }))
                .linear_auto_pickup_instructions,
            None
        );
        assert_eq!(
            normalize_config(&json!({ "linearAutoPickupInstructions": "\u{0007}" }))
                .linear_auto_pickup_instructions,
            None
        );
        assert_eq!(
            normalize_config(&json!({
                "linearAutoPickupInstructions": "Read \u{001b}]8;;https://example.test/runbook?token=secret\u{0007}the runbook\u{001b}]8;;\u{0007}."
            }))
            .linear_auto_pickup_instructions
            .as_deref(),
            Some("Read the runbook.")
        );
        assert_eq!(
            normalize_config(&json!({ "linearAutoPickupInstructions": 123 }))
                .linear_auto_pickup_instructions,
            None
        );
        assert_eq!(
            normalize_config(&json!({
                "linearAutoPickupInstructions": "  Run cargo test.\nOpen a draft PR.  "
            }))
            .linear_auto_pickup_instructions
            .as_deref(),
            Some("Run cargo test.\nOpen a draft PR.")
        );

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let config = AppConfig {
            linear_auto_pickup_instructions: Some("Run tempest review before committing.".into()),
            ..AppConfig::default()
        };
        config.save(&paths).unwrap();
        let on_disk = read_json(&paths.config_file()).unwrap();
        assert_eq!(
            on_disk["linearAutoPickupInstructions"],
            "Run tempest review before committing."
        );
        assert_eq!(
            AppConfig::load(&paths).linear_auto_pickup_instructions.as_deref(),
            Some("Run tempest review before committing.")
        );

        // ptrack's are its own.
        let mut config = AppConfig::load(&paths);
        assert_eq!(config.auto_pickup_instructions(IssueTracker::Ptrack), None);
        config.set_auto_pickup_instructions(IssueTracker::Ptrack, Some("Use my server.".into()));
        config.save(&paths).unwrap();
        let config = AppConfig::load(&paths);
        assert_eq!(config.auto_pickup_instructions(IssueTracker::Ptrack), Some("Use my server."));
        assert_eq!(
            config.auto_pickup_instructions(IssueTracker::Linear),
            Some("Run tempest review before committing.")
        );
    }

    #[test]
    fn omlx_settings_round_trip_and_drop_invalid_values() {
        assert_eq!(normalize_config(&json!({})).omlx, None);
        assert_eq!(
            normalize_config(&json!({
                "omlx": { "host": "   ", "port": 0, "model": "-flag" }
            }))
            .omlx,
            None
        );
        assert_eq!(
            normalize_config(&json!({
                "omlx": { "host": "bad host", "port": 70000, "model": "qwen3.5" }
            }))
            .omlx,
            Some(OmlxConfig { host: None, port: None, model: Some("qwen3.5".into()) })
        );
        assert_eq!(
            normalize_config(&json!({
                "omlx": { "host": "local\u{0000}host" }
            }))
            .omlx,
            None
        );

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let config = AppConfig {
            omlx_path: Some("/Applications/oMLX.app/Contents/MacOS/omlx-cli".into()),
            omlx_args: Some(vec!["--cross-session".into()]),
            omlx: Some(OmlxConfig {
                host: Some("127.0.0.1".into()),
                port: Some(8080),
                model: Some("mlx-community/Qwen3-Coder".into()),
            }),
            ..AppConfig::default()
        };
        config.save(&paths).unwrap();
        let on_disk = read_json(&paths.config_file()).unwrap();
        assert_eq!(on_disk["omlxPath"], "/Applications/oMLX.app/Contents/MacOS/omlx-cli");
        assert_eq!(on_disk["omlxArgs"], json!(["--cross-session"]));
        assert_eq!(
            on_disk["omlx"],
            json!({
                "host": "127.0.0.1",
                "port": 8080,
                "model": "mlx-community/Qwen3-Coder",
            })
        );
        let reloaded = AppConfig::load(&paths);
        assert_eq!(reloaded.omlx_path, config.omlx_path);
        assert_eq!(reloaded.omlx_args, config.omlx_args);
        assert_eq!(reloaded.omlx, config.omlx);
        assert!(!reloaded.unknown.contains_key("omlx"));
        assert!(!reloaded.unknown.contains_key("omlxPath"));
        assert!(!reloaded.unknown.contains_key("omlxArgs"));
    }
}
