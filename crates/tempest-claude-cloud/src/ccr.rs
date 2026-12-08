//! Claude Code Cloud / Web sessions API (`anthropic-beta: ccr-byoc-2025-07-29`).
//!
//! Uses Claude Code's own OAuth token (`Authorization: Bearer <token>`) and
//! organization UUID (`x-organization-uuid: <org_uuid>`).
//!
//! Endpoints:
//! - `GET /api/oauth/profile` (fallback org UUID lookup with `oauth-2025-04-20`)
//! - `GET /v1/environment_providers/private/organizations/{org}/environments`
//! - `GET /v1/sessions`
//! - `POST /v1/sessions`
//! - `GET /v1/sessions/{id}`
//! - `GET /v1/sessions/{id}/events`
//! - `POST /v1/sessions/{id}/events`
//! - `POST /v1/sessions/{id}/archive`

use std::collections::HashSet;

use serde_json::{Value, json};
use uuid::Uuid;

use crate::http::{self, Endpoints, HttpTransport};
use crate::managed::extract_content_text;
use crate::{
    ANTHROPIC_VERSION, CCR_BETA, CloudEnvironment, CloudSession, CreateCloudSessionRequest, Error,
    OAUTH_BETA, Result, SessionEvent, SessionEventKind, SessionSource, SessionStatus,
    claude_code_web_url, validate_id,
};

const MAX_PAGES: usize = 50;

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

fn items_array(v: &Value) -> &[Value] {
    v.get("data")
        .or_else(|| v.get("sessions"))
        .or_else(|| v.get("environments"))
        .or_else(|| v.get("events"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn ccr_headers<'a>(bearer: &'a str, org_uuid: &'a str) -> [(&'a str, &'a str); 4] {
    [
        ("Authorization", bearer),
        ("anthropic-version", ANTHROPIC_VERSION),
        ("anthropic-beta", CCR_BETA),
        ("x-organization-uuid", org_uuid),
    ]
}

/// Resolve the user's organization UUID via `GET /api/oauth/profile`.
pub fn fetch_org_uuid(
    transport: &dyn HttpTransport,
    endpoints: &Endpoints,
    access_token: &str,
) -> Result<String> {
    let bearer = format!("Bearer {access_token}");
    let headers = [("Authorization", bearer.as_str()), ("anthropic-beta", OAUTH_BETA)];
    let val = http::get_json(transport, &endpoints.url("/api/oauth/profile"), &headers)?;
    val.get("organization")
        .and_then(|o| str_field(o, &["uuid", "id"]))
        .or_else(|| str_field(&val, &["organization_uuid", "organizationUuid"]))
        .map(str::to_owned)
        .ok_or_else(|| {
            Error::Api("OAuth profile response did not include an organization UUID".into())
        })
}

pub fn parse_environment(v: &Value) -> Option<CloudEnvironment> {
    let id = str_field(v, &["environment_id", "id"])?.to_owned();
    let name = str_field(v, &["name", "title"]).unwrap_or(&id).to_owned();
    let kind = str_field(v, &["kind", "provider", "type"]).map(str::to_owned);
    let state = str_field(v, &["state", "status"]).map(str::to_owned);
    Some(CloudEnvironment { id, source: SessionSource::ClaudeCodeCloud, name, kind, state })
}

pub fn parse_session(v: &Value) -> Option<CloudSession> {
    let id = str_field(v, &["id", "session_id"])?.to_owned();
    let raw_status = str_field(v, &["session_status", "status"]).unwrap_or("unknown").to_owned();
    let archived_at = str_field(v, &["archived_at"]).map(str::to_owned);
    let mut status = SessionStatus::parse(&raw_status);
    if archived_at.is_some() {
        status = SessionStatus::Archived;
    }
    let title = str_field(v, &["title"])
        .or_else(|| v.get("metadata").and_then(|m| str_field(m, &["title", "name"])))
        .unwrap_or("")
        .to_owned();
    let ctx = v.get("session_context");
    let model = ctx
        .and_then(|c| str_field(c, &["model"]))
        .or_else(|| str_field(v, &["model"]))
        .map(str::to_owned);
    let (repo_url, branch) = extract_git_info(ctx);
    let environment_id = str_field(v, &["environment_id"])
        .or_else(|| ctx.and_then(|c| str_field(c, &["environment_id"])))
        .map(str::to_owned);
    Some(CloudSession {
        web_url: claude_code_web_url(&id),
        id,
        source: SessionSource::ClaudeCodeCloud,
        title,
        status,
        raw_status,
        model,
        agent_id: None,
        agent_name: None,
        environment_id,
        repo_url,
        branch,
        mount_path: None,
        created_at: str_field(v, &["created_at"]).map(str::to_owned),
        updated_at: str_field(v, &["updated_at"]).map(str::to_owned),
        archived_at,
    })
}

fn extract_git_info(ctx: Option<&Value>) -> (Option<String>, Option<String>) {
    let Some(ctx) = ctx else {
        return (None, None);
    };
    let mut repo_url = None;
    let mut branch = None;
    if let Some(sources) = ctx.get("sources").and_then(Value::as_array) {
        for src in sources {
            if str_field(src, &["type"]) == Some("git_repository") {
                repo_url = str_field(src, &["url"]).map(str::to_owned);
                branch = str_field(src, &["revision", "branch"]).map(str::to_owned);
                break;
            }
        }
    }
    if let Some(outcomes) = ctx.get("outcomes").and_then(Value::as_array) {
        for outcome in outcomes {
            if let Some(git_info) = outcome.get("git_info") {
                if repo_url.is_none() {
                    repo_url = str_field(git_info, &["repo", "url"]).map(str::to_owned);
                }
                if let Some(b) = git_info
                    .get("branches")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(Value::as_str)
                {
                    branch = Some(b.to_owned());
                }
            }
        }
    }
    (repo_url, branch)
}

pub fn parse_events(v: &Value) -> Vec<SessionEvent> {
    // CCR events may be wrapped in `{ type: "event", data: { ... } }` or flat.
    let inner = if str_field(v, &["type"]) == Some("event") && v.get("data").is_some() {
        v.get("data").unwrap_or(v)
    } else {
        v
    };
    let raw_type = str_field(inner, &["type"])
        .or_else(|| str_field(v, &["type"]))
        .unwrap_or("other")
        .to_owned();
    let id = str_field(inner, &["uuid", "id"])
        .or_else(|| str_field(v, &["uuid", "id"]))
        .unwrap_or("")
        .to_owned();
    let timestamp = str_field(inner, &["timestamp", "created_at", "processed_at"])
        .or_else(|| str_field(v, &["timestamp", "created_at", "processed_at"]))
        .map(str::to_owned);

    match raw_type.as_str() {
        "user" | "user.message" => {
            let content = inner
                .get("message")
                .and_then(|m| m.get("content"))
                .or_else(|| inner.get("content"));
            let mut out = Vec::new();
            if let Some(Value::Array(blocks)) = content {
                let mut text_parts = Vec::new();
                let mut text_seq = 0usize;
                let flush_text = |out: &mut Vec<SessionEvent>,
                                  text_parts: &mut Vec<String>,
                                  text_seq: &mut usize| {
                    if !text_parts.is_empty() {
                        let ev_id = if id.is_empty() {
                            String::new()
                        } else if *text_seq == 0 {
                            id.clone()
                        } else {
                            format!("{id}:txt:{text_seq}")
                        };
                        *text_seq += 1;
                        out.push(SessionEvent {
                            id: ev_id,
                            kind: SessionEventKind::UserMessage,
                            timestamp: timestamp.clone(),
                            text: std::mem::take(text_parts).join("\n"),
                            tool_name: None,
                            tool_use_id: None,
                            requires_confirmation: false,
                            is_error: false,
                            stop_reason: None,
                            raw_type: Some(raw_type.clone()),
                        });
                    }
                };
                for (idx, block) in blocks.iter().enumerate() {
                    match str_field(block, &["type"]) {
                        Some("tool_result") => {
                            flush_text(&mut out, &mut text_parts, &mut text_seq);
                            let res_text =
                                block.get("content").map(extract_content_text).unwrap_or_default();
                            let tool_use_id = str_field(block, &["tool_use_id"]).map(str::to_owned);
                            let is_error =
                                block.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                            out.push(SessionEvent {
                                id: if id.is_empty() {
                                    String::new()
                                } else {
                                    format!("{id}:tr:{idx}")
                                },
                                kind: SessionEventKind::ToolResult,
                                timestamp: timestamp.clone(),
                                text: res_text,
                                tool_name: None,
                                tool_use_id,
                                requires_confirmation: false,
                                is_error,
                                stop_reason: None,
                                raw_type: Some("tool_result".to_owned()),
                            });
                        }
                        Some("text") => {
                            if let Some(t) = block.get("text").and_then(Value::as_str)
                                && !t.is_empty()
                            {
                                text_parts.push(t.to_owned());
                            }
                        }
                        _ => {
                            if let Some(t) = block.as_str().filter(|s| !s.is_empty()) {
                                text_parts.push(t.to_owned());
                            }
                        }
                    }
                }
                flush_text(&mut out, &mut text_parts, &mut text_seq);
            } else if let Some(c) = content {
                let text = extract_content_text(c);
                if !text.is_empty() {
                    out.push(SessionEvent {
                        id,
                        kind: SessionEventKind::UserMessage,
                        timestamp,
                        text,
                        tool_name: None,
                        tool_use_id: None,
                        requires_confirmation: false,
                        is_error: false,
                        stop_reason: None,
                        raw_type: Some(raw_type),
                    });
                }
            }
            out
        }
        "assistant" | "agent.message" => {
            let content = inner
                .get("message")
                .and_then(|m| m.get("content"))
                .or_else(|| inner.get("content"));
            let mut out = Vec::new();
            if let Some(Value::Array(blocks)) = content {
                let mut text_parts = Vec::new();
                for (idx, block) in blocks.iter().enumerate() {
                    match str_field(block, &["type"]) {
                        Some("text") => {
                            if let Some(t) = block.get("text").and_then(Value::as_str)
                                && !t.is_empty()
                            {
                                text_parts.push(t.to_owned());
                            }
                        }
                        Some("tool_use") => {
                            if !text_parts.is_empty() {
                                out.push(SessionEvent {
                                    id: if id.is_empty() {
                                        String::new()
                                    } else {
                                        format!("{id}:txt:{idx}")
                                    },
                                    kind: SessionEventKind::AgentMessage,
                                    timestamp: timestamp.clone(),
                                    text: std::mem::take(&mut text_parts).join("\n"),
                                    tool_name: None,
                                    tool_use_id: None,
                                    requires_confirmation: false,
                                    is_error: false,
                                    stop_reason: None,
                                    raw_type: Some(raw_type.clone()),
                                });
                            }
                            let tool_name = str_field(block, &["name"]).map(str::to_owned);
                            let tool_use_id = str_field(block, &["id"]).map(str::to_owned);
                            let input_text = block
                                .get("input")
                                .map(|inp| {
                                    serde_json::to_string_pretty(inp)
                                        .unwrap_or_else(|_| inp.to_string())
                                })
                                .unwrap_or_default();
                            out.push(SessionEvent {
                                id: tool_use_id.clone().unwrap_or_else(|| {
                                    if id.is_empty() {
                                        String::new()
                                    } else {
                                        format!("{id}:tu:{idx}")
                                    }
                                }),
                                kind: SessionEventKind::ToolUse,
                                timestamp: timestamp.clone(),
                                text: input_text,
                                tool_name,
                                tool_use_id,
                                requires_confirmation: false,
                                is_error: false,
                                stop_reason: None,
                                raw_type: Some("tool_use".to_owned()),
                            });
                        }
                        _ => {}
                    }
                }
                if !text_parts.is_empty() {
                    out.push(SessionEvent {
                        id,
                        kind: SessionEventKind::AgentMessage,
                        timestamp,
                        text: text_parts.join("\n"),
                        tool_name: None,
                        tool_use_id: None,
                        requires_confirmation: false,
                        is_error: false,
                        stop_reason: None,
                        raw_type: Some(raw_type),
                    });
                }
            } else if let Some(c) = content {
                let text = extract_content_text(c);
                if !text.is_empty() {
                    out.push(SessionEvent {
                        id,
                        kind: SessionEventKind::AgentMessage,
                        timestamp,
                        text,
                        tool_name: None,
                        tool_use_id: None,
                        requires_confirmation: false,
                        is_error: false,
                        stop_reason: None,
                        raw_type: Some(raw_type),
                    });
                }
            }
            out
        }
        "result" => {
            let is_error = inner.get("is_error").and_then(Value::as_bool).unwrap_or(false);
            let text = str_field(inner, &["result", "subtype", "message"])
                .unwrap_or(if is_error { "Session finished with error" } else { "Turn completed" })
                .to_owned();
            vec![SessionEvent {
                id,
                kind: if is_error {
                    SessionEventKind::Error
                } else {
                    SessionEventKind::StatusChange
                },
                timestamp,
                text,
                tool_name: None,
                tool_use_id: None,
                requires_confirmation: false,
                is_error,
                stop_reason: str_field(inner, &["subtype"]).map(str::to_owned),
                raw_type: Some(raw_type),
            }]
        }
        "system" => {
            let subtype = str_field(inner, &["subtype"]).unwrap_or("system");
            let text = str_field(inner, &["message"]).unwrap_or(subtype).to_owned();
            vec![SessionEvent {
                id,
                kind: SessionEventKind::StatusChange,
                timestamp,
                text,
                tool_name: None,
                tool_use_id: None,
                requires_confirmation: false,
                is_error: false,
                stop_reason: None,
                raw_type: Some(raw_type),
            }]
        }
        _ => crate::managed::parse_event(inner).into_iter().collect(),
    }
}

pub fn parse_event(v: &Value) -> Option<SessionEvent> {
    parse_events(v).into_iter().next()
}

pub fn list_environments(
    transport: &dyn HttpTransport,
    endpoints: &Endpoints,
    access_token: &str,
    org_uuid: &str,
) -> Result<Vec<CloudEnvironment>> {
    let org = validate_id(org_uuid)?;
    let bearer = format!("Bearer {access_token}");
    let path = format!("/v1/environment_providers/private/organizations/{org}/environments");
    let val = http::get_json(transport, &endpoints.url(&path), &ccr_headers(&bearer, org))?;
    Ok(items_array(&val).iter().filter_map(parse_environment).collect())
}

pub fn list_sessions(
    transport: &dyn HttpTransport,
    endpoints: &Endpoints,
    access_token: &str,
    org_uuid: &str,
    include_archived: bool,
) -> Result<Vec<CloudSession>> {
    let org = validate_id(org_uuid)?;
    let bearer = format!("Bearer {access_token}");
    let mut sessions = Vec::new();
    let mut cursor: Option<(&'static str, String)> = None;
    let mut seen_cursors = HashSet::new();

    for _ in 0..MAX_PAGES {
        let path = match &cursor {
            Some((param, val)) => {
                let encoded: String = form_urlencoded::Serializer::new(String::new())
                    .append_pair(param, val)
                    .finish();
                format!("/v1/sessions?{encoded}")
            }
            None => "/v1/sessions".to_owned(),
        };
        let val = http::get_json(transport, &endpoints.url(&path), &ccr_headers(&bearer, org))?;
        let page_items: Vec<CloudSession> =
            items_array(&val).iter().filter_map(parse_session).collect();
        let last_seen_id = page_items.last().map(|s| s.id.clone());
        sessions.extend(page_items);

        let has_more = val.get("has_more").and_then(Value::as_bool).unwrap_or(false);
        let next = if let Some(page) = str_field(&val, &["next_page"]) {
            Some(("page", page.to_owned()))
        } else if has_more {
            str_field(&val, &["last_id"])
                .map(str::to_owned)
                .or(last_seen_id)
                .map(|id| ("after_id", id))
        } else {
            None
        };
        match next {
            Some((k, v)) if seen_cursors.insert(v.clone()) => cursor = Some((k, v)),
            _ => break,
        }
    }
    if !include_archived {
        sessions.retain(|s| s.status != SessionStatus::Archived);
    }
    Ok(sessions)
}

pub fn get_session(
    transport: &dyn HttpTransport,
    endpoints: &Endpoints,
    access_token: &str,
    org_uuid: &str,
    session_id: &str,
) -> Result<CloudSession> {
    let org = validate_id(org_uuid)?;
    let id = validate_id(session_id)?;
    let bearer = format!("Bearer {access_token}");
    let val = http::get_json(
        transport,
        &endpoints.url(&format!("/v1/sessions/{id}")),
        &ccr_headers(&bearer, org),
    )?;
    parse_session(&val)
        .ok_or_else(|| Error::Api("Claude Code Cloud response did not include a session id".into()))
}

pub fn create_session(
    transport: &dyn HttpTransport,
    endpoints: &Endpoints,
    access_token: &str,
    org_uuid: &str,
    req: &CreateCloudSessionRequest,
) -> Result<CloudSession> {
    let org = validate_id(org_uuid)?;
    let prompt = req.prompt.trim();
    if prompt.is_empty() {
        return Err(Error::InvalidInput("Prompt must not be empty".into()));
    }
    let bearer = format!("Bearer {access_token}");
    let env_id = match req.environment_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => validate_id(id)?.to_owned(),
        None => {
            let envs = list_environments(transport, endpoints, access_token, org)?;
            envs.into_iter()
                .next()
                .map(|e| e.id)
                .ok_or_else(|| {
                    Error::NotConfigured(
                        "No Claude Code Cloud environment found for this account. Create one at claude.ai/code or specify an environment ID.".into(),
                    )
                })?
        }
    };

    let mut sources = Vec::new();
    if let Some(url) = req.repo_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let mut src = json!({
            "type": "git_repository",
            "url": url,
        });
        if let Some(rev) = req.branch.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            src["revision"] = Value::String(rev.to_owned());
        }
        sources.push(src);
    }
    let mut session_context = json!({
        "sources": sources,
        "outcomes": [],
    });
    if let Some(model) = req.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        session_context["model"] = Value::String(model.to_owned());
    }
    let mut body = json!({
        "environment_id": env_id,
        "session_context": session_context,
        "events": [
            {
                "type": "event",
                "data": {
                    "type": "user",
                    "message": {
                        "role": "user",
                        "content": prompt,
                    }
                }
            }
        ],
    });
    if let Some(title) = req.title.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        body["title"] = Value::String(title.to_owned());
    }
    let val = http::post_json(
        transport,
        &endpoints.url("/v1/sessions"),
        &ccr_headers(&bearer, org),
        &body,
    )?;
    parse_session(&val)
        .ok_or_else(|| Error::Api("Claude Code Cloud create response missed session id".into()))
}

pub fn list_events(
    transport: &dyn HttpTransport,
    endpoints: &Endpoints,
    access_token: &str,
    org_uuid: &str,
    session_id: &str,
) -> Result<Vec<SessionEvent>> {
    let org = validate_id(org_uuid)?;
    let id = validate_id(session_id)?;
    let bearer = format!("Bearer {access_token}");
    let base_path = format!("/v1/sessions/{id}/events");
    let mut events = Vec::new();
    let mut cursor: Option<(&'static str, String)> = None;
    let mut seen_cursors = HashSet::new();

    for _ in 0..MAX_PAGES {
        let path = match &cursor {
            Some((param, val)) => {
                let encoded: String = form_urlencoded::Serializer::new(String::new())
                    .append_pair(param, val)
                    .finish();
                format!("{base_path}?{encoded}")
            }
            None => base_path.clone(),
        };
        let val = http::get_json(transport, &endpoints.url(&path), &ccr_headers(&bearer, org))?;
        let raw_items = items_array(&val);
        let last_seen_id =
            raw_items.last().and_then(|v| str_field(v, &["uuid", "id"])).map(str::to_owned);
        events.extend(raw_items.iter().flat_map(parse_events));

        let has_more = val.get("has_more").and_then(Value::as_bool).unwrap_or(false);
        let next = if let Some(page) = str_field(&val, &["next_page"]) {
            Some(("page", page.to_owned()))
        } else if has_more {
            str_field(&val, &["last_id"])
                .map(str::to_owned)
                .or(last_seen_id)
                .map(|cursor_id| ("after_id", cursor_id))
        } else {
            None
        };
        match next {
            Some((k, v)) if seen_cursors.insert(v.clone()) => cursor = Some((k, v)),
            _ => break,
        }
    }
    Ok(events)
}

pub fn send_message(
    transport: &dyn HttpTransport,
    endpoints: &Endpoints,
    access_token: &str,
    org_uuid: &str,
    session_id: &str,
    text: &str,
) -> Result<()> {
    let org = validate_id(org_uuid)?;
    let id = validate_id(session_id)?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidInput("Message must not be empty".into()));
    }
    let bearer = format!("Bearer {access_token}");
    // Follow-up events on `/v1/sessions/{id}/events` are sent directly as
    // unwrapped `user` event objects with a uuid and session_id.
    let body = json!({
        "events": [
            {
                "type": "user",
                "uuid": Uuid::new_v4().to_string(),
                "session_id": id,
                "message": {
                    "role": "user",
                    "content": trimmed,
                }
            }
        ]
    });
    let _ = http::post_json(
        transport,
        &endpoints.url(&format!("/v1/sessions/{id}/events")),
        &ccr_headers(&bearer, org),
        &body,
    )?;
    Ok(())
}

pub fn archive_session(
    transport: &dyn HttpTransport,
    endpoints: &Endpoints,
    access_token: &str,
    org_uuid: &str,
    session_id: &str,
) -> Result<CloudSession> {
    let org = validate_id(org_uuid)?;
    let id = validate_id(session_id)?;
    let bearer = format!("Bearer {access_token}");
    let reply = transport.post_json(
        &endpoints.url(&format!("/v1/sessions/{id}/archive")),
        &ccr_headers(&bearer, org),
        &json!({}),
    )?;
    if reply.status == 409 {
        // HTTP 409 means the session was already archived (e.g. retried request
        // or archived from another window); fetch or synthesize the archived session.
        let mut session = get_session(transport, endpoints, access_token, org, id)?;
        session.status = SessionStatus::Archived;
        session.raw_status = "archived".to_owned();
        return Ok(session);
    }
    let val = reply.check_ok()?;
    parse_session(&val).ok_or_else(|| Error::Api("Archive response missed session object".into()))
}
