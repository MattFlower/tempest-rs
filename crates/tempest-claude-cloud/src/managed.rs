//! Anthropic Managed Agents API (`anthropic-beta: managed-agents-2026-04-01`).
//!
//! Endpoints:
//! - `GET /v1/agents`
//! - `GET /v1/environments`
//! - `GET /v1/sessions`
//! - `POST /v1/sessions`
//! - `GET /v1/sessions/{id}`
//! - `POST /v1/sessions/{id}/archive`
//! - `GET /v1/sessions/{id}/events`
//! - `POST /v1/sessions/{id}/events`
//! - `GET /v1/sessions/{id}/events/stream` (SSE)

use std::collections::HashSet;
use std::sync::atomic::AtomicBool;

use serde_json::{Value, json};

use crate::http::{self, Endpoints, HttpTransport};
use crate::{
    ANTHROPIC_VERSION, CloudEnvironment, CloudSession, CreateManagedSessionRequest,
    CreateManagedSessionResult, Error, MANAGED_AGENTS_BETA, ManagedAgentDef, Result, SessionEvent,
    SessionEventKind, SessionSource, SessionStatus, validate_id,
};

/// Upper bound on pages followed in a single paginated listing so a broken
/// server cursor can never cause an unbounded loop.
const MAX_PAGES: usize = 50;

fn headers(api_key: &str) -> [(&str, &str); 3] {
    [
        ("x-api-key", api_key),
        ("anthropic-version", ANTHROPIC_VERSION),
        ("anthropic-beta", MANAGED_AGENTS_BETA),
    ]
}

fn str_field<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(s) =
            v.get(*key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
        {
            return Some(s);
        }
    }
    None
}

fn items_array(v: &Value) -> Result<&[Value]> {
    if let Some(arr) = v.as_array() {
        return Ok(arr.as_slice());
    }
    v.get("data")
        .or_else(|| v.get("sessions"))
        .or_else(|| v.get("agents"))
        .or_else(|| v.get("environments"))
        .or_else(|| v.get("events"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| Error::Api("unexpected Managed Agents response: missing list field".into()))
}

pub(crate) fn extract_content_text(value: &Value) -> String {
    if let Some(s) = value.as_str() {
        return s.to_owned();
    }
    if let Some(arr) = value.as_array() {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                parts.push(text.to_owned());
            } else if let Some(text) = item.as_str() {
                parts.push(text.to_owned());
            } else if let Some(inner) = item.get("content") {
                let nested = extract_content_text(inner);
                if !nested.is_empty() {
                    parts.push(nested);
                }
            }
        }
        return parts.join("\n");
    }
    if let Some(obj) = value.as_object() {
        if let Some(text) = obj.get("text").and_then(Value::as_str) {
            return text.to_owned();
        }
        if let Some(inner) = obj.get("content") {
            return extract_content_text(inner);
        }
    }
    String::new()
}

pub fn parse_agent(v: &Value) -> Option<ManagedAgentDef> {
    let id = str_field(v, &["id"])?.to_owned();
    let name = str_field(v, &["name"]).unwrap_or(&id).to_owned();
    let model = v
        .get("model")
        .and_then(|m| m.as_str().or_else(|| m.get("id").and_then(Value::as_str)))
        .map(str::to_owned);
    Some(ManagedAgentDef {
        id,
        name,
        description: str_field(v, &["description"]).map(str::to_owned),
        model,
        version: v.get("version").and_then(Value::as_u64),
    })
}

pub fn parse_environment(v: &Value) -> Option<CloudEnvironment> {
    let id = str_field(v, &["id", "environment_id"])?.to_owned();
    let name = str_field(v, &["name", "title"]).unwrap_or(&id).to_owned();
    let kind = v
        .get("config")
        .and_then(|c| str_field(c, &["type"]))
        .or_else(|| str_field(v, &["kind", "type"]))
        .map(str::to_owned);
    let state = str_field(v, &["state", "status"]).map(str::to_owned);
    Some(CloudEnvironment { id, source: SessionSource::ManagedAgent, name, kind, state })
}

pub fn parse_session(v: &Value) -> Option<CloudSession> {
    let id = str_field(v, &["id", "session_id"])?.to_owned();
    let raw_status = str_field(v, &["status", "session_status"]).unwrap_or("unknown").to_owned();
    let archived_at = str_field(v, &["archived_at"]).map(str::to_owned);
    let mut status = SessionStatus::parse(&raw_status);
    if archived_at.is_some() {
        status = SessionStatus::Archived;
    }
    let title = str_field(v, &["title"])
        .or_else(|| v.get("metadata").and_then(|m| str_field(m, &["title", "name"])))
        .unwrap_or("")
        .to_owned();
    let (agent_id, agent_name) = match v.get("agent") {
        Some(Value::String(s)) => (Some(s.clone()), None),
        Some(Value::Object(_)) => (
            v.get("agent").and_then(|a| str_field(a, &["id"])).map(str::to_owned),
            v.get("agent").and_then(|a| str_field(a, &["name"])).map(str::to_owned),
        ),
        _ => (str_field(v, &["agent_id"]).map(str::to_owned), None),
    };
    let environment_id = str_field(v, &["environment_id"])
        .or_else(|| v.get("environment").and_then(|e| str_field(e, &["id"])))
        .map(str::to_owned);
    let (repo_url, branch, mount_path) = v
        .get("resources")
        .and_then(Value::as_array)
        .and_then(|resources| {
            resources.iter().find_map(|r| {
                if str_field(r, &["type"]) != Some("github_repository") {
                    return None;
                }
                let url = str_field(r, &["url"]).map(str::to_owned)?;
                let br = r
                    .get("checkout")
                    .and_then(|c| str_field(c, &["name", "ref", "branch"]))
                    .map(str::to_owned);
                let mount = str_field(r, &["mount_path"]).map(str::to_owned);
                Some((Some(url), br, mount))
            })
        })
        .unwrap_or((None, None, None));
    Some(CloudSession {
        id,
        source: SessionSource::ManagedAgent,
        title,
        status,
        raw_status,
        model: v
            .get("agent")
            .and_then(|a| a.get("model"))
            .and_then(|m| m.as_str().or_else(|| m.get("id").and_then(Value::as_str)))
            .map(str::to_owned),
        agent_id,
        agent_name,
        environment_id,
        repo_url,
        branch,
        mount_path,
        created_at: str_field(v, &["created_at"]).map(str::to_owned),
        updated_at: str_field(v, &["updated_at"]).map(str::to_owned),
        archived_at,
        web_url: None,
    })
}

pub fn parse_event(v: &Value) -> Option<SessionEvent> {
    let raw_type = str_field(v, &["type"])?.to_owned();
    let id = str_field(v, &["id"]).unwrap_or("").to_owned();
    let timestamp = str_field(v, &["processed_at", "created_at", "timestamp"]).map(str::to_owned);

    match raw_type.as_str() {
        "user.message" => Some(SessionEvent {
            id,
            kind: SessionEventKind::UserMessage,
            timestamp,
            text: v.get("content").map(extract_content_text).unwrap_or_default(),
            tool_name: None,
            tool_use_id: None,
            requires_confirmation: false,
            is_error: false,
            stop_reason: None,
            raw_type: Some(raw_type),
        }),
        "agent.message" => Some(SessionEvent {
            id,
            kind: SessionEventKind::AgentMessage,
            timestamp,
            text: v.get("content").map(extract_content_text).unwrap_or_default(),
            tool_name: None,
            tool_use_id: None,
            requires_confirmation: false,
            is_error: false,
            stop_reason: None,
            raw_type: Some(raw_type),
        }),
        "agent.tool_use" | "agent.mcp_tool_use" | "agent.custom_tool_use" => {
            let tool_name = str_field(v, &["name", "tool_name"]).map(str::to_owned);
            let tool_use_id = str_field(v, &["tool_use_id", "id"]).map(str::to_owned);
            let input_text = v
                .get("input")
                .map(|inp| serde_json::to_string_pretty(inp).unwrap_or_else(|_| inp.to_string()))
                .unwrap_or_default();
            let requires_confirmation =
                matches!(
                    str_field(v, &["evaluated_permission"]),
                    Some("ask" | "always_ask" | "requires_confirmation")
                ) || v.get("requires_confirmation").and_then(Value::as_bool).unwrap_or(false);
            Some(SessionEvent {
                id,
                kind: SessionEventKind::ToolUse,
                timestamp,
                text: input_text,
                tool_name,
                tool_use_id,
                requires_confirmation,
                is_error: false,
                stop_reason: None,
                raw_type: Some(raw_type),
            })
        }
        "agent.tool_result" | "agent.mcp_tool_result" | "user.custom_tool_result" => {
            let tool_use_id =
                str_field(v, &["tool_use_id", "mcp_tool_use_id", "custom_tool_use_id"])
                    .map(str::to_owned);
            let text = v.get("content").map(extract_content_text).unwrap_or_default();
            let is_error = v.get("is_error").and_then(Value::as_bool).unwrap_or(false);
            Some(SessionEvent {
                id,
                kind: SessionEventKind::ToolResult,
                timestamp,
                text,
                tool_name: None,
                tool_use_id,
                requires_confirmation: false,
                is_error,
                stop_reason: None,
                raw_type: Some(raw_type),
            })
        }
        "user.tool_confirmation" => {
            let tool_use_id = str_field(v, &["tool_use_id"]).map(str::to_owned);
            let result = str_field(v, &["result"]).unwrap_or("unknown");
            let deny = str_field(v, &["deny_message"]);
            let text = match deny {
                Some(reason) => format!("{result}: {reason}"),
                None => result.to_owned(),
            };
            Some(SessionEvent {
                id,
                kind: SessionEventKind::ToolConfirmation,
                timestamp,
                text,
                tool_name: None,
                tool_use_id,
                requires_confirmation: false,
                is_error: result == "deny",
                stop_reason: None,
                raw_type: Some(raw_type),
            })
        }
        "user.interrupt" => Some(SessionEvent {
            id,
            kind: SessionEventKind::StatusChange,
            timestamp,
            text: "Interrupted by user".to_owned(),
            tool_name: None,
            tool_use_id: None,
            requires_confirmation: false,
            is_error: false,
            stop_reason: None,
            raw_type: Some(raw_type),
        }),
        "session.status_running" => Some(SessionEvent {
            id,
            kind: SessionEventKind::StatusChange,
            timestamp,
            text: "Session running".to_owned(),
            tool_name: None,
            tool_use_id: None,
            requires_confirmation: false,
            is_error: false,
            stop_reason: None,
            raw_type: Some(raw_type),
        }),
        "session.status_rescheduled" | "session.status_rescheduling" => Some(SessionEvent {
            id,
            kind: SessionEventKind::StatusChange,
            timestamp,
            text: "Session rescheduled".to_owned(),
            tool_name: None,
            tool_use_id: None,
            requires_confirmation: false,
            is_error: false,
            stop_reason: None,
            raw_type: Some(raw_type),
        }),
        "session.status_idle" => {
            let stop_reason = v
                .get("stop_reason")
                .and_then(|s| str_field(s, &["type"]).or_else(|| s.as_str()))
                .map(str::to_owned);
            let text = match stop_reason.as_deref() {
                Some("requires_action") => "Waiting for action".to_owned(),
                Some("end_turn") => "Finished turn (idle)".to_owned(),
                Some(other) => format!("Session idle ({other})"),
                None => "Session idle".to_owned(),
            };
            Some(SessionEvent {
                id,
                kind: SessionEventKind::StatusChange,
                timestamp,
                text,
                tool_name: None,
                tool_use_id: None,
                requires_confirmation: false,
                is_error: false,
                stop_reason,
                raw_type: Some(raw_type),
            })
        }
        "session.status_terminated" => Some(SessionEvent {
            id,
            kind: SessionEventKind::StatusChange,
            timestamp,
            text: "Session terminated".to_owned(),
            tool_name: None,
            tool_use_id: None,
            requires_confirmation: false,
            is_error: false,
            stop_reason: None,
            raw_type: Some(raw_type),
        }),
        "session.deleted" => Some(SessionEvent {
            id,
            kind: SessionEventKind::StatusChange,
            timestamp,
            text: "Session deleted".to_owned(),
            tool_name: None,
            tool_use_id: None,
            requires_confirmation: false,
            is_error: false,
            stop_reason: None,
            raw_type: Some(raw_type),
        }),
        "session.error" => {
            let msg = v
                .get("error")
                .and_then(|e| str_field(e, &["message"]).or_else(|| e.as_str()))
                .or_else(|| str_field(v, &["message"]))
                .unwrap_or("Session error")
                .to_owned();
            Some(SessionEvent {
                id,
                kind: SessionEventKind::Error,
                timestamp,
                text: msg,
                tool_name: None,
                tool_use_id: None,
                requires_confirmation: false,
                is_error: true,
                stop_reason: None,
                raw_type: Some(raw_type),
            })
        }
        // Skip internal telemetry spans from the primary conversation timeline.
        other if other.starts_with("span.") => None,
        _ => {
            let text = v
                .get("content")
                .map(extract_content_text)
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| raw_type.clone());
            Some(SessionEvent {
                id,
                kind: SessionEventKind::Other,
                timestamp,
                text,
                tool_name: None,
                tool_use_id: None,
                requires_confirmation: false,
                is_error: false,
                stop_reason: None,
                raw_type: Some(raw_type),
            })
        }
    }
}

fn append_query_param(base_path: &str, key: &str, value: &str) -> String {
    let sep = if base_path.contains('?') { '&' } else { '?' };
    let encoded: String =
        form_urlencoded::Serializer::new(String::new()).append_pair(key, value).finish();
    format!("{base_path}{sep}{encoded}")
}

fn fetch_all_pages<T>(
    transport: &dyn HttpTransport,
    endpoints: &Endpoints,
    api_key: &str,
    base_path: &str,
    mut parse_item: impl FnMut(&Value) -> Option<T>,
) -> Result<Vec<T>> {
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors = HashSet::new();
    let mut truncated = false;
    for page_idx in 0..MAX_PAGES {
        let path = match cursor.as_deref() {
            Some(page) => append_query_param(base_path, "page", page),
            None => base_path.to_owned(),
        };
        let val = http::get_json(transport, &endpoints.url(&path), &headers(api_key))?;
        out.extend(items_array(&val)?.iter().filter_map(&mut parse_item));
        let next = str_field(&val, &["next_page"]).map(str::to_owned);
        match next {
            Some(page) if seen_cursors.insert(page.clone()) => {
                if page_idx + 1 == MAX_PAGES {
                    truncated = true;
                    break;
                }
                cursor = Some(page);
            }
            _ => break,
        }
    }
    if truncated {
        return Err(Error::Api(format!(
            "Managed Agents pagination for {base_path} exceeded {MAX_PAGES} pages"
        )));
    }
    Ok(out)
}

pub fn list_agents(
    transport: &dyn HttpTransport,
    endpoints: &Endpoints,
    api_key: &str,
) -> Result<Vec<ManagedAgentDef>> {
    fetch_all_pages(transport, endpoints, api_key, "/v1/agents", parse_agent)
}

pub fn list_environments(
    transport: &dyn HttpTransport,
    endpoints: &Endpoints,
    api_key: &str,
) -> Result<Vec<CloudEnvironment>> {
    fetch_all_pages(transport, endpoints, api_key, "/v1/environments", parse_environment)
}

pub fn list_sessions(
    transport: &dyn HttpTransport,
    endpoints: &Endpoints,
    api_key: &str,
    include_archived: bool,
) -> Result<Vec<CloudSession>> {
    let path = if include_archived { "/v1/sessions?include_archived=true" } else { "/v1/sessions" };
    let mut sessions = fetch_all_pages(transport, endpoints, api_key, path, parse_session)?;
    if !include_archived {
        sessions.retain(|s| s.status != SessionStatus::Archived);
    }
    Ok(sessions)
}

pub fn get_session(
    transport: &dyn HttpTransport,
    endpoints: &Endpoints,
    api_key: &str,
    session_id: &str,
) -> Result<CloudSession> {
    let id = validate_id(session_id)?;
    let val = http::get_json(
        transport,
        &endpoints.url(&format!("/v1/sessions/{id}")),
        &headers(api_key),
    )?;
    parse_session(&val)
        .ok_or_else(|| Error::Api("Managed Agents response did not include a session id".into()))
}

pub fn create_session(
    transport: &dyn HttpTransport,
    endpoints: &Endpoints,
    api_key: &str,
    req: &CreateManagedSessionRequest,
) -> Result<CreateManagedSessionResult> {
    let agent_id = validate_id(&req.agent_id)?;
    let env_id = validate_id(&req.environment_id)?;
    let agent_value = match req.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(model) => json!({
            "type": "agent_with_overrides",
            "id": agent_id,
            "model": { "id": model },
        }),
        None => Value::String(agent_id.to_owned()),
    };
    let mut body = json!({
        "agent": agent_value,
        "environment_id": env_id,
    });
    if let Some(title) = req.title.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        body["title"] = Value::String(title.to_owned());
    }
    if let Some(repo) = &req.repo {
        let mut res = json!({
            "type": "github_repository",
            "url": repo.url.trim(),
            "mount_path": if repo.mount_path.trim().is_empty() { "/workspace/repo" } else { repo.mount_path.trim() },
        });
        if let Some(branch) = repo.branch.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            res["checkout"] = json!({ "type": "branch", "name": branch });
        }
        if let Some(tok) =
            repo.authorization_token.as_deref().map(str::trim).filter(|s| !s.is_empty())
        {
            res["authorization_token"] = Value::String(tok.to_owned());
        }
        body["resources"] = json!([res]);
    }
    let val = http::post_json(transport, &endpoints.url("/v1/sessions"), &headers(api_key), &body)?;
    let mut session = parse_session(&val)
        .ok_or_else(|| Error::Api("Managed Agents create response missed session id".into()))?;
    let mut prompt_error = None;
    if let Some(prompt) = req.prompt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        match send_message(transport, endpoints, api_key, &session.id, prompt) {
            Ok(()) => {
                // Re-fetch post-prompt status so callers see Running rather than
                // the pre-prompt Idle state returned by POST /v1/sessions.
                if let Ok(refreshed) = get_session(transport, endpoints, api_key, &session.id) {
                    session = refreshed;
                } else if session.status == SessionStatus::Idle {
                    session.status = SessionStatus::Running;
                    session.raw_status = "running".to_owned();
                }
            }
            Err(err) => {
                prompt_error = Some(err.to_string());
            }
        }
    }
    Ok(CreateManagedSessionResult { session, prompt_error })
}

pub fn list_events(
    transport: &dyn HttpTransport,
    endpoints: &Endpoints,
    api_key: &str,
    session_id: &str,
) -> Result<Vec<SessionEvent>> {
    let id = validate_id(session_id)?;
    let path = format!("/v1/sessions/{id}/events?order=asc&limit=1000");
    fetch_all_pages(transport, endpoints, api_key, &path, parse_event)
}

pub fn send_message(
    transport: &dyn HttpTransport,
    endpoints: &Endpoints,
    api_key: &str,
    session_id: &str,
    text: &str,
) -> Result<()> {
    let id = validate_id(session_id)?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidInput("Message must not be empty".into()));
    }
    let body = json!({
        "events": [
            {
                "type": "user.message",
                "content": [{ "type": "text", "text": trimmed }],
            }
        ]
    });
    let _ = http::post_json(
        transport,
        &endpoints.url(&format!("/v1/sessions/{id}/events")),
        &headers(api_key),
        &body,
    )?;
    Ok(())
}

pub fn send_tool_confirmation(
    transport: &dyn HttpTransport,
    endpoints: &Endpoints,
    api_key: &str,
    session_id: &str,
    tool_use_id: &str,
    allow: bool,
    deny_message: Option<&str>,
) -> Result<()> {
    let id = validate_id(session_id)?;
    let tool_id = validate_id(tool_use_id)?;
    let mut event = json!({
        "type": "user.tool_confirmation",
        "tool_use_id": tool_id,
        "result": if allow { "allow" } else { "deny" },
    });
    if !allow && let Some(msg) = deny_message.map(str::trim).filter(|s| !s.is_empty()) {
        event["deny_message"] = Value::String(msg.to_owned());
    }
    let body = json!({ "events": [event] });
    let _ = http::post_json(
        transport,
        &endpoints.url(&format!("/v1/sessions/{id}/events")),
        &headers(api_key),
        &body,
    )?;
    Ok(())
}

pub fn interrupt(
    transport: &dyn HttpTransport,
    endpoints: &Endpoints,
    api_key: &str,
    session_id: &str,
) -> Result<()> {
    let id = validate_id(session_id)?;
    let body = json!({ "events": [{ "type": "user.interrupt" }] });
    let _ = http::post_json(
        transport,
        &endpoints.url(&format!("/v1/sessions/{id}/events")),
        &headers(api_key),
        &body,
    )?;
    Ok(())
}

pub fn archive_session(
    transport: &dyn HttpTransport,
    endpoints: &Endpoints,
    api_key: &str,
    session_id: &str,
) -> Result<CloudSession> {
    let id = validate_id(session_id)?;
    let val = http::post_json(
        transport,
        &endpoints.url(&format!("/v1/sessions/{id}/archive")),
        &headers(api_key),
        &json!({}),
    )?;
    parse_session(&val).ok_or_else(|| Error::Api("Archive response missed session object".into()))
}

/// Follow live SSE events for a Managed Agent session (`GET /v1/sessions/{id}/events/stream`).
/// `on_open` is invoked once the HTTP stream is established so callers can
/// backfill REST history strictly after the live subscription is active.
pub fn stream_events(
    transport: &dyn HttpTransport,
    endpoints: &Endpoints,
    api_key: &str,
    session_id: &str,
    stop: &AtomicBool,
    mut on_open: impl FnMut(),
    mut on_event: impl FnMut(SessionEvent),
) -> Result<()> {
    let id = validate_id(session_id)?;
    transport.stream_sse(
        &endpoints.url(&format!("/v1/sessions/{id}/events/stream")),
        &headers(api_key),
        stop,
        &mut on_open,
        &mut |payload| {
            if let Ok(json) = serde_json::from_str::<Value>(payload)
                && let Some(event) = parse_event(&json)
            {
                on_event(event);
            }
        },
    )
}
