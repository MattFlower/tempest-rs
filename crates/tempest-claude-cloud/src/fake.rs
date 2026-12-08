//! Stand-in Anthropic Cloud + Managed Agents server implemented as an
//! in-process [`HttpTransport`], so unit, CLI, and GPUI harness tests run
//! deterministically and offline with zero sockets or port bindings.

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::credentials::{
    MemoryApiKeyStore, OAuthCredentialSource, ResolvedOAuth, StaticOAuthProvider,
};
use crate::http::{HttpTransport, Reply, read_sse_lines};
use crate::{CCR_BETA, CloudClient, Endpoints, MANAGED_AGENTS_BETA, Result};

#[derive(Clone, Debug)]
struct FakeSession {
    id: String,
    is_ccr: bool,
    title: String,
    status: String,
    agent_id: Option<String>,
    environment_id: String,
    repo_url: Option<String>,
    branch: Option<String>,
    mount_path: Option<String>,
    model: Option<String>,
    created_at: String,
    updated_at: String,
    archived_at: Option<String>,
    events: Vec<Value>,
}

#[derive(Default)]
struct State {
    org_uuid: String,
    valid_oauth: String,
    valid_api_key: String,
    next_id: u64,
    agents: Vec<Value>,
    managed_envs: Vec<Value>,
    ccr_envs: Vec<Value>,
    sessions: HashMap<String, FakeSession>,
    stream_events: HashMap<String, Vec<Value>>,
}

impl State {
    fn next_seq(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }
}

#[derive(Clone)]
pub struct FakeAnthropicServer {
    state: Arc<Mutex<State>>,
}

impl FakeAnthropicServer {
    pub fn start() -> Self {
        let mut state = State {
            org_uuid: "org-test-1234".into(),
            valid_oauth: "oauth-test-token".into(),
            valid_api_key: "sk-ant-test-key-1234".into(),
            next_id: 10,
            agents: vec![json!({
                "id": "agent_01builder",
                "object": "agent",
                "name": "Code Reviewer",
                "description": "Reviews pull requests and runs tests",
                "model": "claude-sonnet-4-6",
                "version": 2,
            })],
            managed_envs: vec![json!({
                "id": "env_01managed",
                "object": "environment",
                "name": "Anthropic Cloud Sandbox",
                "config": { "type": "cloud" },
            })],
            ccr_envs: vec![json!({
                "environment_id": "env_01ccr",
                "name": "Default Cloud VM",
                "kind": "anthropic_cloud",
                "state": "active",
            })],
            sessions: HashMap::new(),
            stream_events: HashMap::new(),
        };

        state.sessions.insert(
            "session_01cloud".into(),
            FakeSession {
                id: "session_01cloud".into(),
                is_ccr: true,
                title: "Fix flaky auth test".into(),
                status: "active".into(),
                agent_id: None,
                environment_id: "env_01ccr".into(),
                repo_url: Some("https://github.com/acme/tempest".into()),
                branch: Some("fix/flaky-auth".into()),
                mount_path: None,
                model: Some("claude-opus-4-6".into()),
                created_at: "2026-12-06T20:00:00Z".into(),
                updated_at: "2026-12-06T21:00:00Z".into(),
                archived_at: None,
                events: vec![
                    json!({
                        "type": "event",
                        "data": {
                            "type": "user",
                            "uuid": "evt_c1",
                            "timestamp": "2026-12-06T20:00:01Z",
                            "message": { "role": "user", "content": "Fix the flaky auth test" }
                        }
                    }),
                    json!({
                        "type": "event",
                        "data": {
                            "type": "assistant",
                            "uuid": "evt_c2",
                            "timestamp": "2026-12-06T20:01:00Z",
                            "message": {
                                "role": "assistant",
                                "content": [{ "type": "text", "text": "Investigating auth_test.rs now." }]
                            }
                        }
                    }),
                ],
            },
        );

        state.sessions.insert(
            "sesn_01managed".into(),
            FakeSession {
                id: "sesn_01managed".into(),
                is_ccr: false,
                title: "Nightly dependency audit".into(),
                status: "requires_action".into(),
                agent_id: Some("agent_01builder".into()),
                environment_id: "env_01managed".into(),
                repo_url: Some("https://github.com/acme/tempest".into()),
                branch: Some("main".into()),
                mount_path: Some("/workspace/repo".into()),
                model: Some("claude-sonnet-4-6".into()),
                created_at: "2026-12-06T20:30:00Z".into(),
                updated_at: "2026-12-06T21:30:00Z".into(),
                archived_at: None,
                events: vec![
                    json!({
                        "id": "sevt_1",
                        "type": "user.message",
                        "processed_at": "2026-12-06T20:30:01Z",
                        "content": [{ "type": "text", "text": "Audit Cargo.lock for outdated crates." }]
                    }),
                    json!({
                        "id": "sevt_2",
                        "type": "agent.tool_use",
                        "processed_at": "2026-12-06T20:30:05Z",
                        "tool_use_id": "sevt_2",
                        "name": "bash",
                        "input": { "command": "cargo outdated" },
                        "evaluated_permission": "ask"
                    }),
                    json!({
                        "id": "sevt_3",
                        "type": "session.status_idle",
                        "processed_at": "2026-12-06T20:30:06Z",
                        "stop_reason": { "type": "requires_action" }
                    }),
                ],
            },
        );

        state.stream_events.insert(
            "sesn_01managed".into(),
            vec![json!({
                "id": "sevt_stream_1",
                "type": "agent.message",
                "processed_at": "2026-12-06T21:31:00Z",
                "content": [{ "type": "text", "text": "Live streamed update from SSE." }]
            })],
        );

        Self { state: Arc::new(Mutex::new(state)) }
    }

    pub fn endpoints(&self) -> Endpoints {
        Endpoints::at("http://fake-anthropic.local")
    }

    pub fn client(&self) -> CloudClient {
        self.client_with(true, true)
    }

    pub fn client_with(&self, with_oauth: bool, with_api_key: bool) -> CloudClient {
        let oauth = with_oauth.then(|| ResolvedOAuth {
            access_token: "oauth-test-token".into(),
            org_uuid: None,
            source: OAuthCredentialSource::File,
            plan_label: Some("Max 20x".into()),
        });
        let store = if with_api_key {
            MemoryApiKeyStore::with_key("sk-ant-test-key-1234")
        } else {
            MemoryApiKeyStore::default()
        };
        CloudClient::with_parts(
            self.endpoints(),
            Arc::new(self.clone()),
            Arc::new(store),
            Arc::new(StaticOAuthProvider { oauth, env_api_key: None }),
        )
    }

    pub fn push_stream_event(&self, session_id: &str, event: Value) {
        self.state
            .lock()
            .unwrap()
            .stream_events
            .entry(session_id.to_owned())
            .or_default()
            .push(event);
    }

    fn dispatch(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body_json: &Value,
    ) -> Reply {
        let full_path = url.strip_prefix("http://fake-anthropic.local").unwrap_or(url);
        let path = full_path.split('?').next().unwrap_or(full_path);
        let header = |name: &str| {
            headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| *v)
        };
        let beta = header("anthropic-beta").unwrap_or("");

        if method == "GET" && path == "/api/oauth/profile" {
            let st = self.state.lock().unwrap();
            let expected = format!("Bearer {}", st.valid_oauth);
            if header("authorization") != Some(expected.as_str()) {
                return json_reply(401, &json!({ "error": { "message": "Invalid OAuth token" } }));
            }
            return json_reply(200, &json!({ "organization": { "uuid": st.org_uuid } }));
        }

        if beta == MANAGED_AGENTS_BETA {
            let mut st = self.state.lock().unwrap();
            if header("x-api-key") != Some(st.valid_api_key.as_str()) {
                return json_reply(401, &json!({ "error": { "message": "Invalid API key" } }));
            }
            if method == "GET" && path == "/v1/agents" {
                return json_reply(200, &json!({ "data": st.agents }));
            }
            if method == "GET" && path == "/v1/environments" {
                return json_reply(200, &json!({ "data": st.managed_envs }));
            }
            if method == "GET" && path == "/v1/sessions" {
                let list: Vec<Value> = st
                    .sessions
                    .values()
                    .filter(|s| !s.is_ccr)
                    .map(session_to_managed_json)
                    .collect();
                return json_reply(200, &json!({ "data": list, "next_page": null }));
            }
            if method == "POST" && path == "/v1/sessions" {
                let seq = st.next_seq();
                let id = format!("sesn_01new{seq}");
                let (agent, model) = match body_json.get("agent") {
                    Some(Value::String(s)) => (s.clone(), "claude-sonnet-4-6".to_owned()),
                    Some(Value::Object(map)) => {
                        if map.get("type").and_then(Value::as_str) != Some("agent_with_overrides") {
                            return json_reply(
                                400,
                                &json!({ "error": { "message": "Expected agent_with_overrides for model override" } }),
                            );
                        }
                        let Some(model_id) = map
                            .get("model")
                            .and_then(Value::as_object)
                            .and_then(|m| m.get("id"))
                            .and_then(Value::as_str)
                        else {
                            return json_reply(
                                400,
                                &json!({ "error": { "message": "Expected model object with id" } }),
                            );
                        };
                        (
                            map.get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("agent_01builder")
                                .to_owned(),
                            model_id.to_owned(),
                        )
                    }
                    _ => ("agent_01builder".to_owned(), "claude-sonnet-4-6".to_owned()),
                };
                let env_id = body_json
                    .get("environment_id")
                    .and_then(Value::as_str)
                    .unwrap_or("env_01managed")
                    .to_owned();
                let title = body_json
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("New Managed Session")
                    .to_owned();
                let repo_url = body_json
                    .get("resources")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|r| r.get("url"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let branch = body_json
                    .get("resources")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|r| r.get("checkout"))
                    .and_then(|c| c.get("name"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let mount_path = body_json
                    .get("resources")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|r| r.get("mount_path"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let sess = FakeSession {
                    id: id.clone(),
                    is_ccr: false,
                    title,
                    // Real Managed Agents sessions start idle until an event is sent.
                    status: "idle".into(),
                    agent_id: Some(agent),
                    environment_id: env_id,
                    repo_url,
                    branch,
                    mount_path,
                    model: Some(model),
                    created_at: "2026-12-06T22:00:00Z".into(),
                    updated_at: "2026-12-06T22:00:00Z".into(),
                    archived_at: None,
                    events: Vec::new(),
                };
                let reply = session_to_managed_json(&sess);
                st.sessions.insert(id, sess);
                return json_reply(200, &reply);
            }
            if let Some(rest) = path.strip_prefix("/v1/sessions/") {
                if let Some(id) = rest.strip_suffix("/events") {
                    let Some(sess) = st.sessions.get_mut(id) else {
                        return json_reply(
                            404,
                            &json!({ "error": { "message": "Session not found" } }),
                        );
                    };
                    if method == "GET" {
                        return json_reply(200, &json!({ "data": sess.events }));
                    }
                    if method == "POST" {
                        let mut reply_events = Vec::new();
                        for mut ev in body_json
                            .get("events")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default()
                        {
                            let ty =
                                ev.get("type").and_then(Value::as_str).unwrap_or("").to_owned();
                            ev["id"] =
                                Value::String(format!("sevt_posted_{}", sess.events.len() + 1));
                            ev["processed_at"] = Value::String("2026-12-06T22:05:00Z".into());
                            if ty == "user.tool_confirmation" || ty == "user.message" {
                                sess.status = "running".into();
                            } else if ty == "user.interrupt" {
                                sess.status = "idle".into();
                            }
                            sess.updated_at = "2026-12-06T22:05:00Z".into();
                            sess.events.push(ev.clone());
                            reply_events.push(ev);
                        }
                        return json_reply(200, &json!({ "data": reply_events }));
                    }
                }
                if let Some(id) = rest.strip_suffix("/archive") {
                    let Some(sess) = st.sessions.get_mut(id) else {
                        return json_reply(
                            404,
                            &json!({ "error": { "message": "Session not found" } }),
                        );
                    };
                    // Real Managed Agents sessions report status "terminated" + archived_at.
                    sess.status = "terminated".into();
                    sess.archived_at = Some("2026-12-06T22:10:00Z".into());
                    let reply = session_to_managed_json(sess);
                    return json_reply(200, &reply);
                }
                if method == "GET" {
                    return match st.sessions.get(rest).filter(|s| !s.is_ccr) {
                        Some(sess) => json_reply(200, &session_to_managed_json(sess)),
                        None => {
                            json_reply(404, &json!({ "error": { "message": "Session not found" } }))
                        }
                    };
                }
            }
        }

        if beta == CCR_BETA {
            let mut st = self.state.lock().unwrap();
            let expected_auth = format!("Bearer {}", st.valid_oauth);
            if header("authorization") != Some(expected_auth.as_str())
                || header("x-organization-uuid") != Some(st.org_uuid.as_str())
            {
                return json_reply(
                    401,
                    &json!({ "error": { "message": "Invalid CCR credentials" } }),
                );
            }
            if method == "GET"
                && path.starts_with("/v1/environment_providers/private/organizations/")
                && path.ends_with("/environments")
            {
                return json_reply(200, &json!({ "environments": st.ccr_envs }));
            }
            if method == "GET" && path == "/v1/sessions" {
                let list: Vec<Value> =
                    st.sessions.values().filter(|s| s.is_ccr).map(session_to_ccr_json).collect();
                return json_reply(200, &json!({ "data": list, "has_more": false }));
            }
            if method == "POST" && path == "/v1/sessions" {
                let seq = st.next_seq();
                let id = format!("session_01new{seq}");
                let env_id = body_json
                    .get("environment_id")
                    .and_then(Value::as_str)
                    .unwrap_or("env_01ccr")
                    .to_owned();
                let title = body_json
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("New Cloud Session")
                    .to_owned();
                let ctx = body_json.get("session_context");
                let repo_url = ctx
                    .and_then(|c| c.get("sources"))
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|s| s.get("url"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let branch = ctx
                    .and_then(|c| c.get("sources"))
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|s| s.get("revision"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let model =
                    ctx.and_then(|c| c.get("model")).and_then(Value::as_str).map(str::to_owned);
                let events =
                    body_json.get("events").and_then(Value::as_array).cloned().unwrap_or_default();
                let sess = FakeSession {
                    id: id.clone(),
                    is_ccr: true,
                    title,
                    status: "active".into(),
                    agent_id: None,
                    environment_id: env_id,
                    repo_url,
                    branch,
                    mount_path: None,
                    model,
                    created_at: "2026-12-06T22:02:00Z".into(),
                    updated_at: "2026-12-06T22:02:00Z".into(),
                    archived_at: None,
                    events,
                };
                let reply = session_to_ccr_json(&sess);
                st.sessions.insert(id, sess);
                return json_reply(200, &reply);
            }
            if let Some(rest) = path.strip_prefix("/v1/sessions/") {
                if let Some(id) = rest.strip_suffix("/events") {
                    let Some(sess) = st.sessions.get_mut(id) else {
                        return json_reply(
                            404,
                            &json!({ "error": { "message": "Session not found" } }),
                        );
                    };
                    if method == "GET" {
                        return json_reply(200, &json!({ "data": sess.events }));
                    }
                    if method == "POST" {
                        let events = body_json
                            .get("events")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        for ev in &events {
                            if ev.get("type").and_then(Value::as_str) != Some("user") {
                                return json_reply(
                                    400,
                                    &json!({ "error": { "message": "Expected unwrapped user event on /events" } }),
                                );
                            }
                        }
                        for ev in events {
                            sess.events.push(ev);
                        }
                        sess.updated_at = "2026-12-06T22:06:00Z".into();
                        return json_reply(200, &json!({ "ok": true }));
                    }
                }
                if let Some(id) = rest.strip_suffix("/archive") {
                    let Some(sess) = st.sessions.get_mut(id) else {
                        return json_reply(
                            404,
                            &json!({ "error": { "message": "Session not found" } }),
                        );
                    };
                    sess.status = "archived".into();
                    sess.archived_at = Some("2026-12-06T22:10:00Z".into());
                    let reply = session_to_ccr_json(sess);
                    return json_reply(200, &reply);
                }
                if method == "GET" {
                    return match st.sessions.get(rest).filter(|s| s.is_ccr) {
                        Some(sess) => json_reply(200, &session_to_ccr_json(sess)),
                        None => {
                            json_reply(404, &json!({ "error": { "message": "Session not found" } }))
                        }
                    };
                }
            }
        }

        json_reply(
            404,
            &json!({ "error": { "message": format!("Unknown route {method} {path}") } }),
        )
    }
}

impl HttpTransport for FakeAnthropicServer {
    fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<Reply> {
        Ok(self.dispatch("GET", url, headers, &Value::Null))
    }

    fn post_json(&self, url: &str, headers: &[(&str, &str)], body: &Value) -> Result<Reply> {
        Ok(self.dispatch("POST", url, headers, body))
    }

    fn stream_sse(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        stop: &AtomicBool,
        on_open: &mut dyn FnMut(),
        on_data: &mut dyn FnMut(&str),
    ) -> Result<()> {
        let full_path = url.strip_prefix("http://fake-anthropic.local").unwrap_or(url);
        let path = full_path.split('?').next().unwrap_or(full_path);
        let st = self.state.lock().unwrap();
        let api_key =
            headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("x-api-key")).map(|(_, v)| *v);
        if api_key != Some(st.valid_api_key.as_str()) {
            return Err(crate::Error::Unauthorized("HTTP 401: Invalid API key".into()));
        }
        let id = path
            .strip_prefix("/v1/sessions/")
            .and_then(|r| r.strip_suffix("/events/stream"))
            .unwrap_or("");
        let events = st.stream_events.get(id).cloned().unwrap_or_default();
        drop(st);
        on_open();
        let mut wire = String::new();
        for ev in events {
            wire.push_str("data: ");
            wire.push_str(&ev.to_string());
            wire.push_str("\n\n");
        }
        read_sse_lines(Cursor::new(wire.into_bytes()), stop, on_data)
    }
}

fn json_reply(status: u16, body: &Value) -> Reply {
    Reply { status, body: serde_json::to_string(body).unwrap_or_else(|_| "{}".into()) }
}

fn session_to_managed_json(s: &FakeSession) -> Value {
    let mut resources = Vec::new();
    if let Some(url) = &s.repo_url {
        let mut r = json!({ "type": "github_repository", "url": url });
        if let Some(mp) = &s.mount_path {
            r["mount_path"] = Value::String(mp.clone());
        }
        if let Some(b) = &s.branch {
            r["checkout"] = json!({ "type": "branch", "name": b });
        }
        resources.push(r);
    }
    json!({
        "type": "session",
        "id": s.id,
        "title": s.title,
        "status": s.status,
        "agent": {
            "type": "agent",
            "id": s.agent_id.clone().unwrap_or_default(),
            "name": "Code Reviewer",
            "model": { "id": s.model.clone().unwrap_or_default() },
        },
        "environment_id": s.environment_id,
        "resources": resources,
        "created_at": s.created_at,
        "updated_at": s.updated_at,
        "archived_at": s.archived_at,
    })
}

fn session_to_ccr_json(s: &FakeSession) -> Value {
    let mut sources = Vec::new();
    if let Some(url) = &s.repo_url {
        sources.push(json!({
            "type": "git_repository",
            "url": url,
            "revision": s.branch.clone().unwrap_or_else(|| "main".into()),
        }));
    }
    json!({
        "id": s.id,
        "title": s.title,
        "session_status": s.status,
        "environment_id": s.environment_id,
        "session_context": {
            "sources": sources,
            "outcomes": [],
            "model": s.model,
        },
        "created_at": s.created_at,
        "updated_at": s.updated_at,
        "archived_at": s.archived_at,
    })
}
