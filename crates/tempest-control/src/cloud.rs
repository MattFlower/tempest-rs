//! Formatting and error mapping for `tempest cloud` CLI commands.

use tempest_claude_cloud::{
    CloudAuthStatus, CloudClient, CloudEnvironment, CloudSession, Error as CloudError,
    ListSessionsResult, ManagedAgentDef, SessionEvent, SessionEventKind, SessionSource,
    pending_tool_approvals,
};
use tempest_core::browser::snapshot::strip_terminal_escapes;

use crate::types::ControlError;

pub fn map_cloud_error(err: CloudError) -> ControlError {
    match err {
        CloudError::NotConfigured(msg) => ControlError::new(412, "not_configured", msg),
        CloudError::Unauthorized(msg) => ControlError::new(401, "unauthorized", msg),
        CloudError::InvalidInput(msg) => ControlError::bad_request(msg),
        CloudError::Network(msg) => ControlError::new(503, "network_error", msg),
        CloudError::Api(msg) => ControlError::new(502, "api_error", msg),
        CloudError::Store(msg) => ControlError::new(500, "store_error", msg),
    }
}

/// Strip terminal escape sequences and C0/DEL control characters while
/// keeping newlines/tabs for multiline event bodies.
pub fn clean_multiline(text: &str) -> String {
    strip_terminal_escapes(text)
        .chars()
        .filter(|&c| c == '\n' || c == '\t' || !c.is_control())
        .collect()
}

/// Strip terminal escape sequences and collapse newlines/tabs/control
/// characters to single spaces for single-line CLI metadata fields.
pub fn clean_inline(text: &str) -> String {
    strip_terminal_escapes(text).chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

/// Infer which backend owns a session id when `--source` is omitted.
/// `sesn_` is Managed Agents; `session_` is Claude Code Cloud; otherwise try
/// whichever backend is connected.
pub fn resolve_source(
    client: &CloudClient,
    session_id: &str,
    explicit: Option<SessionSource>,
) -> SessionSource {
    if let Some(src) = explicit {
        return src;
    }
    let trimmed = session_id.trim();
    if trimmed.starts_with("sesn_") {
        return SessionSource::ManagedAgent;
    }
    if trimmed.starts_with("session_") {
        return SessionSource::ClaudeCodeCloud;
    }
    let status = client.auth_status(true);
    if status.claude_code_connected {
        SessionSource::ClaudeCodeCloud
    } else {
        SessionSource::ManagedAgent
    }
}

pub fn format_status(status: &CloudAuthStatus) -> String {
    let mut lines = Vec::new();
    if status.claude_code_connected {
        let src = status.claude_code_source.map(|s| s.label()).unwrap_or("OAuth");
        let plan = status
            .claude_code_plan
            .as_deref()
            .map(|p| format!(" ({})", clean_inline(p)))
            .unwrap_or_default();
        lines.push(format!("Claude Code Cloud: connected via {src}{plan}"));
    } else if let Some(note) = &status.claude_code_note {
        lines.push(format!("Claude Code Cloud: unavailable ({})", clean_inline(note)));
    } else {
        lines.push("Claude Code Cloud: not connected (sign in with `claude` or set CLAUDE_CODE_OAUTH_TOKEN)".into());
    }

    if status.managed_agents_connected {
        let src = status.managed_agents_source.map(|s| s.label()).unwrap_or("API key");
        let hint = status
            .managed_agents_key_hint
            .as_deref()
            .map(|h| format!(" ({})", clean_inline(h)))
            .unwrap_or_default();
        lines.push(format!("Managed Agents:    connected via {src}{hint}"));
    } else if let Some(note) = &status.managed_agents_note {
        lines.push(format!("Managed Agents:    unavailable ({})", clean_inline(note)));
    } else {
        lines.push("Managed Agents:    not connected (add an API key in Settings → Claude Cloud or set ANTHROPIC_API_KEY)".into());
    }
    lines.join("\n")
}

pub fn format_sessions(listed: &ListSessionsResult) -> String {
    let mut lines = Vec::new();
    if listed.sessions.is_empty() {
        lines.push("No cloud or managed sessions found.".into());
    } else {
        for s in &listed.sessions {
            let title = clean_inline(s.display_title());
            let mut detail = Vec::new();
            if let Some(repo) = &s.repo_url {
                detail.push(clean_inline(repo));
            }
            if let Some(branch) = &s.branch {
                detail.push(format!("branch {}", clean_inline(branch)));
            }
            if let Some(agent) = s.agent_name.as_deref().or(s.agent_id.as_deref()) {
                detail.push(format!("agent {}", clean_inline(agent)));
            }
            let suffix = if detail.is_empty() {
                String::new()
            } else {
                format!(" — {}", detail.join(", "))
            };
            lines.push(format!(
                "{}  [{}]  [{}]  {}{}",
                clean_inline(&s.id),
                s.source.short_label(),
                s.status.label(),
                title,
                suffix
            ));
        }
    }
    for warn in &listed.warnings {
        lines.push(format!("Warning: {}", clean_inline(warn)));
    }
    lines.join("\n")
}

pub fn format_session_detail(session: &CloudSession, events: &[SessionEvent]) -> String {
    let mut lines = vec![
        format!("ID:          {}", clean_inline(&session.id)),
        format!("Source:      {}", session.source.label()),
        format!("Title:       {}", clean_inline(session.display_title())),
        format!("Status:      {} ({})", session.status.label(), clean_inline(&session.raw_status)),
    ];
    if let Some(model) = &session.model {
        lines.push(format!("Model:       {}", clean_inline(model)));
    }
    if let Some(agent) = session.agent_name.as_deref().or(session.agent_id.as_deref()) {
        lines.push(format!("Agent:       {}", clean_inline(agent)));
    }
    if let Some(env) = &session.environment_id {
        lines.push(format!("Environment: {}", clean_inline(env)));
    }
    if let Some(repo) = &session.repo_url {
        lines.push(format!("Repository:  {}", clean_inline(repo)));
    }
    if let Some(branch) = &session.branch {
        lines.push(format!("Branch:      {}", clean_inline(branch)));
    }
    if let Some(url) = &session.web_url {
        lines.push(format!("Web URL:     {}", clean_inline(url)));
    }
    let pending = pending_tool_approvals(events);
    if !pending.is_empty() {
        lines.push(String::new());
        lines.push("Pending tool approvals:".into());
        for p in pending {
            lines.push(format!(
                "  - {} ({}): {}",
                clean_inline(&p.tool_use_id),
                clean_inline(&p.tool_name),
                clean_inline(&p.input_preview)
            ));
        }
    }
    if !events.is_empty() {
        lines.push(String::new());
        lines.push(format!("Events ({}):", events.len()));
        lines.push(format_events(events));
    }
    lines.join("\n")
}

pub fn format_events(events: &[SessionEvent]) -> String {
    if events.is_empty() {
        return "No events recorded yet.".into();
    }
    events
        .iter()
        .map(|ev| {
            let role = match ev.kind {
                SessionEventKind::UserMessage => "user".to_owned(),
                SessionEventKind::AgentMessage => "assistant".to_owned(),
                SessionEventKind::ToolUse => {
                    format!("tool:{}", clean_inline(ev.tool_name.as_deref().unwrap_or("call")))
                }
                SessionEventKind::ToolResult => "tool_result".to_owned(),
                SessionEventKind::ToolConfirmation => "tool_confirmation".to_owned(),
                SessionEventKind::StatusChange => "status".to_owned(),
                SessionEventKind::Error => "error".to_owned(),
                SessionEventKind::Other => clean_inline(ev.raw_type.as_deref().unwrap_or("event")),
            };
            let ts = ev
                .timestamp
                .as_deref()
                .map(|t| format!("[{}] ", clean_inline(t)))
                .unwrap_or_default();
            let text = clean_multiline(&ev.text);
            format!("{ts}{role}: {text}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn format_agents(agents: &[ManagedAgentDef]) -> String {
    if agents.is_empty() {
        return "No Managed Agents defined on this account.".into();
    }
    agents
        .iter()
        .map(|a| {
            let model = clean_inline(a.model.as_deref().unwrap_or("-"));
            let desc = a
                .description
                .as_deref()
                .map(|d| format!(" — {}", clean_inline(d)))
                .unwrap_or_default();
            format!("{}  {}  [{}]{}", clean_inline(&a.id), clean_inline(&a.name), model, desc)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn format_environments(envs: &[CloudEnvironment]) -> String {
    if envs.is_empty() {
        return "No cloud environments found.".into();
    }
    envs.iter()
        .map(|e| {
            let kind = e.kind.as_deref().unwrap_or("-");
            format!(
                "{}  [{}]  {} ({})",
                clean_inline(&e.id),
                e.source.short_label(),
                clean_inline(&e.name),
                clean_inline(kind)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}
