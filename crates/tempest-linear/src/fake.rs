//! A stand-in Linear on loopback for tests: the GraphQL API (viewer, one
//! issue, issue search), the token endpoint (code exchange with PKCE, and
//! refresh with rotation, as Linear does) and revocation. Built with the
//! `test-support` feature.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::http::Endpoints;
use crate::oauth::challenge_for;

/// One request the fake answered.
#[derive(Clone, Debug)]
pub struct Recorded {
    pub path: String,
    pub authorization: Option<String>,
    pub body: String,
}

#[derive(Default)]
struct State {
    viewer: Value,
    issues: Vec<Value>,
    /// Accepted API keys.
    api_keys: Vec<String>,
    access_token: String,
    refresh_token: String,
    /// Seconds each access token is said to last.
    expires_in: u64,
    refreshes: u32,
    /// Authorization codes, and the PKCE challenge each was issued for.
    codes: HashMap<String, String>,
    revoked: Vec<String>,
    /// Answer revocations with a server error.
    revoke_fails: bool,
    requests: Vec<Recorded>,
}

/// The stand-in. Stops when dropped.
pub struct FakeLinear {
    pub endpoints: Endpoints,
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    port: u16,
}

/// A full issue as Linear's API returns it.
pub fn issue_json(identifier: &str, title: &str, description: &str, branch: &str) -> Value {
    let number: u64 = identifier.rsplit('-').next().and_then(|n| n.parse().ok()).unwrap_or(1);
    let team = identifier.split('-').next().unwrap_or("TEM");
    json!({
        "id": format!("id-{identifier}"),
        "identifier": identifier,
        "number": number as f64,
        "title": title,
        "url": format!("https://linear.app/acme/issue/{identifier}/x"),
        "updatedAt": "2026-12-06T10:00:00.000Z",
        "priority": 0,
        "state": { "name": "Todo", "type": "unstarted" },
        "team": { "key": team, "name": "Tempest" },
        "assignee": { "name": "Matt" },
        "creator": { "name": "Matt" },
        "labels": { "nodes": [] },
        "description": description,
        "branchName": branch
    })
}

impl FakeLinear {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake Linear");
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(State {
            viewer: json!({
                "id": "user-1", "name": "Matt", "email": "matt@example.com",
                "organization": { "name": "Acme", "urlKey": "acme" }
            }),
            access_token: "at-0".into(),
            refresh_token: "rt-0".into(),
            expires_in: 86_399,
            ..State::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let (thread_state, thread_stop) = (state.clone(), stop.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if thread_stop.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(stream) = stream {
                    let state = thread_state.clone();
                    std::thread::spawn(move || handle(stream, &state));
                }
            }
        });
        Self { endpoints: Endpoints::at(&format!("http://127.0.0.1:{port}")), state, stop, port }
    }

    /// Answer `issue` and list it in searches.
    pub fn add_issue(&self, issue: Value) {
        self.state.lock().unwrap().issues.push(issue);
    }

    /// Accept this personal API key.
    pub fn accept_api_key(&self, key: &str) {
        self.state.lock().unwrap().api_keys.push(key.to_owned());
    }

    /// Say access tokens last this long.
    pub fn set_expires_in(&self, seconds: u64) {
        self.state.lock().unwrap().expires_in = seconds;
    }

    /// The access token Linear would accept now.
    pub fn access_token(&self) -> String {
        self.state.lock().unwrap().access_token.clone()
    }

    /// The refresh token Linear would accept now.
    pub fn refresh_token(&self) -> String {
        self.state.lock().unwrap().refresh_token.clone()
    }

    /// Stop accepting the current access token (as if it ran out early).
    pub fn expire_access_token(&self) {
        self.state.lock().unwrap().access_token = "expired".into();
    }

    pub fn refreshes(&self) -> u32 {
        self.state.lock().unwrap().refreshes
    }

    /// Make revocations fail (Linear down) or work again.
    pub fn fail_revocations(&self, fail: bool) {
        self.state.lock().unwrap().revoke_fails = fail;
    }

    pub fn revoked(&self) -> Vec<String> {
        self.state.lock().unwrap().revoked.clone()
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.state.lock().unwrap().requests.clone()
    }

    /// Approve a sign-in: what Linear does when the person clicks Allow.
    /// Takes the authorize address, sends the browser back to its
    /// `redirect_uri` with a code, and returns what the loopback answered.
    pub fn approve(&self, authorize_url: &str) -> String {
        let query = authorize_url.split_once('?').map(|(_, q)| q).unwrap_or_default();
        let params: HashMap<String, String> =
            form_urlencoded::parse(query.as_bytes()).into_owned().collect();
        let code = format!("code-{}", self.state.lock().unwrap().codes.len());
        self.state.lock().unwrap().codes.insert(code.clone(), params["code_challenge"].clone());
        let redirect = &params["redirect_uri"];
        let target = format!(
            "{redirect}?code={code}&state={}",
            form_urlencoded::byte_serialize(params["state"].as_bytes()).collect::<String>()
        );
        browser_get(&target)
    }
}

impl Drop for FakeLinear {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

/// GET an `http://localhost:port/path?query` address as a browser would,
/// returning the response's status line and body.
pub fn browser_get(address: &str) -> String {
    let rest = address.trim_start_matches("http://");
    let (host_port, path) = rest.split_once('/').unwrap_or((rest, ""));
    let port = host_port.rsplit(':').next().unwrap_or("80");
    let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).expect("connect to loopback");
    write!(stream, "GET /{path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    response
}

fn handle(stream: TcpStream, state: &Mutex<State>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() {
        return;
    }
    let path = request_line.split(' ').nth(1).unwrap_or("/").to_owned();
    let mut length = 0usize;
    let mut authorization = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() || line == "\r\n" || line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.trim_end().split_once(':') {
            let value = value.trim().to_owned();
            match name.to_ascii_lowercase().as_str() {
                "content-length" => length = value.parse().unwrap_or(0),
                "authorization" => authorization = Some(value),
                _ => {}
            }
        }
    }
    let mut body = vec![0u8; length];
    let _ = reader.read_exact(&mut body);
    let body = String::from_utf8_lossy(&body).into_owned();
    let mut state = state.lock().unwrap();
    state.requests.push(Recorded {
        path: path.clone(),
        authorization: authorization.clone(),
        body: body.clone(),
    });
    let (status, reply) = match path.as_str() {
        "/graphql" => graphql(&mut state, authorization.as_deref(), &body),
        "/oauth/token" => token(&mut state, &body),
        "/oauth/revoke" if state.revoke_fails => (503, json!({ "error": "unavailable" })),
        "/oauth/revoke" => {
            let form: HashMap<String, String> =
                form_urlencoded::parse(body.as_bytes()).into_owned().collect();
            state.revoked.push(form.get("token").cloned().unwrap_or_default());
            (200, json!({}))
        }
        _ => (404, json!({ "error": "not found" })),
    };
    drop(state);
    let text = reply.to_string();
    let reason = if status == 200 { "OK" } else { "Error" };
    let mut stream = stream;
    let _ = write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
}

fn graphql(state: &mut State, authorization: Option<&str>, body: &str) -> (u16, Value) {
    let authorized = match authorization {
        Some(value) if value.starts_with("Bearer ") => value[7..] == state.access_token,
        Some(value) => state.api_keys.iter().any(|key| key == value),
        None => false,
    };
    if !authorized {
        return (
            401,
            json!({ "errors": [{ "message": "Authentication required, not authenticated",
                                 "extensions": { "code": "AUTHENTICATION_ERROR" } }] }),
        );
    }
    let request: Value = serde_json::from_str(body).unwrap_or_default();
    let query = request["query"].as_str().unwrap_or_default();
    if query.contains("viewer") {
        return (200, json!({ "data": { "viewer": state.viewer } }));
    }
    if query.contains("issue(id") {
        let wanted = request["variables"]["id"].as_str().unwrap_or_default().to_ascii_uppercase();
        return match state.issues.iter().find(|i| i["identifier"] == wanted.as_str()) {
            Some(issue) => (200, json!({ "data": { "issue": issue } })),
            None => (200, json!({ "errors": [{ "message": "Entity not found: Issue" }] })),
        };
    }
    if query.contains("issues(") {
        // Cursors are offsets, as text.
        let first = request["variables"]["first"].as_u64().unwrap_or(50) as usize;
        let start: usize =
            request["variables"]["after"].as_str().and_then(|a| a.parse().ok()).unwrap_or(0);
        let end = (start + first).min(state.issues.len());
        let more = end < state.issues.len();
        return (
            200,
            json!({ "data": { "issues": {
                "nodes": state.issues[start.min(end)..end],
                "pageInfo": { "hasNextPage": more, "endCursor": more.then(|| end.to_string()) }
            } } }),
        );
    }
    (200, json!({ "errors": [{ "message": "unknown query" }] }))
}

fn token(state: &mut State, body: &str) -> (u16, Value) {
    let form: HashMap<String, String> =
        form_urlencoded::parse(body.as_bytes()).into_owned().collect();
    let field = |name: &str| form.get(name).map(String::as_str).unwrap_or_default();
    let granted = match field("grant_type") {
        "authorization_code" => {
            let challenge = state.codes.remove(field("code"));
            challenge.is_some_and(|c| c == challenge_for(field("code_verifier")))
                && field("client_id") == crate::oauth::CLIENT_ID
        }
        "refresh_token" => field("refresh_token") == state.refresh_token,
        _ => false,
    };
    if !granted {
        return (
            400,
            json!({ "error": "invalid_grant", "error_description": "grant is not valid" }),
        );
    }
    state.refreshes += u32::from(field("grant_type") == "refresh_token");
    let n = state.refreshes + 1;
    state.access_token = format!("at-{n}");
    state.refresh_token = format!("rt-{n}");
    (
        200,
        json!({
            "access_token": state.access_token,
            "token_type": "Bearer",
            "expires_in": state.expires_in,
            "scope": "read",
            "refresh_token": state.refresh_token
        }),
    )
}
