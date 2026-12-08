//! Claude Cloud & Managed Agents sessions: listing, creating, following,
//! steering, approving tool calls, interrupting, and archiving remote sessions
//! across both Anthropic remote session planes:
//!
//! 1. **Claude Code Cloud** (`anthropic-beta: ccr-byoc-2025-07-29`, OAuth
//!    credentials shared with `claude` CLI + organization UUID): cloud
//!    sessions started from `claude --cloud`, `claude.ai/code`, or Tempest.
//!    These can also be opened in a browser (`https://claude.ai/code/<id>`) or
//!    pulled into a local terminal via `claude --teleport <id>`.
//! 2. **Claude Managed Agents** (`anthropic-beta: managed-agents-2026-04-01`,
//!    `ANTHROPIC_API_KEY` or a dedicated Keychain key): stateful autonomous
//!    agent sessions backed by Anthropic Console agents and environments, with
//!    real-time SSE event streaming (`/v1/sessions/{id}/events/stream`), tool
//!    confirmations, and interrupts.
//!
//! No UI dependency; all network calls block and must run off the main thread.

pub mod ccr;
pub mod client;
pub mod credentials;
pub mod http;
pub mod managed;

#[cfg(any(test, feature = "test-support"))]
pub mod fake;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use client::CloudClient;
pub use credentials::{
    API_KEY_VAR, CloudAuthStatus, CloudCredentialsProvider, CredentialStore, KeychainApiKeyStore,
    ManagedApiKeySource, MemoryApiKeyStore, OAuthCredentialSource, StaticOAuthProvider,
};
pub use http::Endpoints;

/// Required `anthropic-version` header for Anthropic API requests.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Beta header for Claude Managed Agents (`/v1/agents`, `/v1/environments`, `/v1/sessions`).
pub const MANAGED_AGENTS_BETA: &str = "managed-agents-2026-04-01";
/// Beta header for Claude Code Cloud / CCR sessions (`/v1/sessions`, `/v1/environment_providers`).
pub const CCR_BETA: &str = "ccr-byoc-2025-07-29";
/// Beta header for OAuth profile lookups (`/api/oauth/profile`).
pub const OAUTH_BETA: &str = "oauth-2025-04-20";

/// Which Anthropic remote session plane owns a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionSource {
    /// Claude Code Cloud / Web sessions (`claude.ai/code`, `claude --cloud`).
    ClaudeCodeCloud,
    /// Anthropic Managed Agents API (`anthropic-beta: managed-agents-2026-04-01`).
    ManagedAgent,
}

impl SessionSource {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionSource::ClaudeCodeCloud => "cloud",
            SessionSource::ManagedAgent => "managed",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SessionSource::ClaudeCodeCloud => "Claude Code Cloud",
            SessionSource::ManagedAgent => "Managed Agents",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            SessionSource::ClaudeCodeCloud => "Cloud",
            SessionSource::ManagedAgent => "Managed",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "cloud" | "claude-code-cloud" | "claude-cloud" | "ccr" | "web" => {
                Some(SessionSource::ClaudeCodeCloud)
            }
            "managed" | "managed-agent" | "managed-agents" | "api" => {
                Some(SessionSource::ManagedAgent)
            }
            _ => None,
        }
    }
}

/// Normalized lifecycle status across both Claude Code Cloud and Managed Agents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Running,
    Rescheduling,
    Idle,
    RequiresAction,
    Archived,
    Terminated,
    Error,
    Unknown,
}

impl SessionStatus {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "running" | "active" | "in_progress" | "starting" | "queued" => SessionStatus::Running,
            "rescheduling" | "rescheduled" | "retrying" => SessionStatus::Rescheduling,
            "idle" | "ready" | "completed" | "waiting" | "paused" => SessionStatus::Idle,
            "requires_action" | "needs_input" | "awaiting_approval" | "waiting_for_approval" => {
                SessionStatus::RequiresAction
            }
            "archived" => SessionStatus::Archived,
            "terminated" | "stopped" | "cancelled" | "canceled" | "disconnected" => {
                SessionStatus::Terminated
            }
            "error" | "failed" => SessionStatus::Error,
            _ => SessionStatus::Unknown,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SessionStatus::Running => "Running",
            SessionStatus::Rescheduling => "Rescheduling",
            SessionStatus::Idle => "Idle",
            SessionStatus::RequiresAction => "Action needed",
            SessionStatus::Archived => "Archived",
            SessionStatus::Terminated => "Terminated",
            SessionStatus::Error => "Error",
            SessionStatus::Unknown => "Unknown",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            SessionStatus::Running | SessionStatus::Rescheduling | SessionStatus::RequiresAction
        )
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, SessionStatus::Archived | SessionStatus::Terminated)
    }
}

/// A remote Claude session from either Claude Code Cloud or Managed Agents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudSession {
    pub id: String,
    pub source: SessionSource,
    pub title: String,
    pub status: SessionStatus,
    pub raw_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_url: Option<String>,
}

impl CloudSession {
    /// Display name: the title when non-empty, otherwise the session id.
    pub fn display_title(&self) -> &str {
        let trimmed = self.title.trim();
        if trimmed.is_empty() { &self.id } else { trimmed }
    }

    /// Sort key in milliseconds since Unix epoch (newest first when reversed).
    pub fn sort_timestamp_ms(&self) -> i64 {
        self.updated_at
            .as_deref()
            .or(self.created_at.as_deref())
            .and_then(tempest_core::time::parse_iso8601)
            .unwrap_or(0)
    }
}

/// An Anthropic Managed Agent blueprint (`GET /v1/agents`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedAgentDef {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u64>,
}

/// A remote execution environment (either Claude Code Cloud or Managed Agents).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudEnvironment {
    pub id: String,
    pub source: SessionSource,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
}

/// Normalized timeline event inside a cloud or managed session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionEvent {
    pub id: String,
    pub kind: SessionEventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    #[serde(default)]
    pub requires_confirmation: bool,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_type: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionEventKind {
    UserMessage,
    AgentMessage,
    ToolUse,
    ToolResult,
    ToolConfirmation,
    StatusChange,
    Error,
    Other,
}

/// A tool call waiting for `user.tool_confirmation` (`allow` / `deny`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingToolApproval {
    pub tool_use_id: String,
    pub tool_name: String,
    pub input_preview: String,
}

/// Compute any tool calls in `events` that requested confirmation and have not
/// yet been answered by a matching `ToolConfirmation`/`ToolResult` or cleared
/// by an interrupt, termination, or deletion event.
pub fn pending_tool_approvals(events: &[SessionEvent]) -> Vec<PendingToolApproval> {
    let mut pending: Vec<PendingToolApproval> = Vec::new();
    for event in events {
        if matches!(
            event.raw_type.as_deref(),
            Some("user.interrupt" | "session.status_terminated" | "session.deleted")
        ) {
            pending.clear();
            continue;
        }
        if matches!(event.kind, SessionEventKind::ToolConfirmation | SessionEventKind::ToolResult)
            && let Some(id) = &event.tool_use_id
        {
            pending.retain(|p| p.tool_use_id != *id);
            continue;
        }
        if event.kind == SessionEventKind::ToolUse
            && event.requires_confirmation
            && let Some(id) = &event.tool_use_id
            && !pending.iter().any(|p| p.tool_use_id == *id)
        {
            pending.push(PendingToolApproval {
                tool_use_id: id.clone(),
                tool_name: event.tool_name.clone().unwrap_or_else(|| "tool".to_owned()),
                input_preview: event.text.clone(),
            });
        }
    }
    pending
}

/// Parameters for creating a Claude Code Cloud session (`ccr-byoc-2025-07-29`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateCloudSessionRequest {
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Optional GitHub repository mount for a Managed Agent session.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedRepoMount {
    pub url: String,
    pub mount_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_token: Option<String>,
}

impl std::fmt::Debug for ManagedRepoMount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedRepoMount")
            .field("url", &self.url)
            .field("mount_path", &self.mount_path)
            .field("branch", &self.branch)
            .field("authorization_token", &self.authorization_token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Parameters for creating an Anthropic Managed Agents session (`managed-agents-2026-04-01`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateManagedSessionRequest {
    pub agent_id: String,
    pub environment_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<ManagedRepoMount>,
}

/// Outcome of creating a Managed Agents session when an optional initial prompt
/// is also sent: if the session was created on the server but sending the
/// initial prompt failed, `prompt_error` carries the failure without losing the
/// created session or its ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateManagedSessionResult {
    pub session: CloudSession,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_error: Option<String>,
}

/// Outcome of listing sessions across both backends: sessions plus any
/// non-fatal per-backend warning (so one disconnected or failing backend never
/// hides sessions from the other).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListSessionsResult {
    pub sessions: Vec<CloudSession>,
    pub warnings: Vec<String>,
}

/// Validate a remote session / agent / environment identifier before putting
/// it into a URL path, browser address, or CLI argument.
pub fn validate_id(id: &str) -> Result<&str> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.len() > 160
        || !trimmed.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':'))
    {
        return Err(Error::InvalidInput(format!("invalid session identifier: {id:?}")));
    }
    Ok(trimmed)
}

/// Build the `claude.ai/code/<session_id>` browser address for a validated
/// Claude Code Cloud session id.
pub fn claude_code_web_url(session_id: &str) -> Option<String> {
    let id = validate_id(session_id).ok()?;
    Some(format!("https://claude.ai/code/{id}"))
}

/// Extract a readable error message from an Anthropic API error JSON body.
pub(crate) fn extract_api_error(status: u16, body: &str) -> String {
    if let Ok(json) = serde_json::from_str::<Value>(body)
        && let Some(msg) = json
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .or_else(|| json.get("message").and_then(Value::as_str))
            .or_else(|| json.get("detail").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return format!("HTTP {status}: {msg}");
    }
    let snippet: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if snippet.is_empty() {
        format!("HTTP {status}")
    } else if snippet.chars().count() > 180 {
        let short: String = snippet.chars().take(179).collect();
        format!("HTTP {status}: {short}…")
    } else {
        format!("HTTP {status}: {snippet}")
    }
}

/// What can go wrong talking to Claude Cloud / Managed Agents APIs.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    NotConfigured(String),
    #[error("Authentication failed: {0}")]
    Unauthorized(String),
    #[error("Could not reach Anthropic API: {0}")]
    Network(String),
    #[error("Anthropic API error: {0}")]
    Api(String),
    #[error("{0}")]
    InvalidInput(String),
    #[error("Could not read or save credentials: {0}")]
    Store(String),
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_ids_and_builds_web_url() {
        assert_eq!(validate_id("session_01AbC-9").unwrap(), "session_01AbC-9");
        assert_eq!(
            claude_code_web_url("session_01AbC"),
            Some("https://claude.ai/code/session_01AbC".into())
        );
        for bad in ["", "  ", "-flag", "a/b", "a?b=1", "a b", "../x", "a#frag"] {
            assert!(validate_id(bad).is_err(), "{bad:?}");
            assert_eq!(claude_code_web_url(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn tracks_pending_tool_approvals_until_answered() {
        let tool_use = SessionEvent {
            id: "evt_1".into(),
            kind: SessionEventKind::ToolUse,
            timestamp: None,
            text: "{\"command\":\"rm -rf build\"}".into(),
            tool_name: Some("bash".into()),
            tool_use_id: Some("tu_1".into()),
            requires_confirmation: true,
            is_error: false,
            stop_reason: None,
            raw_type: Some("agent.tool_use".into()),
        };
        assert_eq!(pending_tool_approvals(std::slice::from_ref(&tool_use)).len(), 1);
        let confirm = SessionEvent {
            id: "evt_2".into(),
            kind: SessionEventKind::ToolConfirmation,
            timestamp: None,
            text: "allow".into(),
            tool_name: None,
            tool_use_id: Some("tu_1".into()),
            requires_confirmation: false,
            is_error: false,
            stop_reason: None,
            raw_type: Some("user.tool_confirmation".into()),
        };
        assert!(pending_tool_approvals(&[tool_use, confirm]).is_empty());
    }
}
