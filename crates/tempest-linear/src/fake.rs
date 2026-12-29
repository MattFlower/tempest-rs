//! A stand-in Linear on loopback for tests: the GraphQL API (viewer, one
//! issue, issue search), the token endpoint (code exchange with PKCE, and
//! refresh with rotation, as Linear does) and revocation. Built with the
//! `test-support` feature.
//!
//! [`FakeLinear::start_ptrack`] stands in for a ptrack server instead: the
//! same API, with ptrack's viewer, addresses, permissions and refusals.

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
    /// Workflow states per team key (`TEM` → states array).
    team_states: HashMap<String, Vec<Value>>,
    /// Attachments per issue ID (`id-TEM-9` → attachments array).
    attachments: HashMap<String, Vec<Value>>,
    /// Comments per issue ID (`id-TEM-9` → comments array).
    comments: HashMap<String, Vec<Value>>,
    next_attachment_id: u64,
    /// One-shot simulated competing writer: `(uppercase_identifier -> (other_instance, other_claim))`.
    /// Immediately after `attachmentCreate` writes a claim for that issue, the
    /// fake overwrites it with the competing writer's claim so tests can
    /// deterministically exercise the write-then-verify loser path.
    competing_claims: HashMap<String, (String, String)>,
    /// Accepted API keys.
    api_keys: Vec<String>,
    /// What a ptrack key may do (`read`, `issues:create`); one not here may
    /// do everything.
    key_scopes: HashMap<String, Vec<String>>,
    access_token: String,
    refresh_token: String,
    /// Scope granted by OAuth token responses (default `"read,write"`).
    oauth_scope: String,
    /// Seconds each access token is said to last.
    expires_in: u64,
    refreshes: u32,
    /// Authorization codes, and the PKCE challenge each was issued for.
    codes: HashMap<String, String>,
    revoked: Vec<String>,
    /// Answer revocations with a server error.
    revoke_fails: bool,
    /// Make `issueUpdate` mutations fail with this error message.
    update_error: Option<String>,
    /// Make attachment verification reads (`issue(id) { attachments(...) }`) fail.
    attachment_read_error: Option<String>,
    /// Make `attachmentDelete` mutations fail with this error message.
    attachment_delete_error: Option<String>,
    /// Make comment reads (`comments(...)`) fail with this error message.
    comments_error: Option<String>,
    /// Make paginated comment reads (`after != null`) fail with this error message.
    comments_page_error: Option<String>,
    /// Repeat the same `endCursor` on comment pages (testing cursor loop protection).
    comments_repeat_cursor: bool,
    /// Ignore `$first` on comment reads and return all comments on one final page.
    comments_ignore_limit: bool,
    /// Make further pages of labels (`labels(...)`) fail with this error
    /// message, once this many more have been answered.
    labels_page_error: Option<(usize, String)>,
    /// The `pageInfo` of every page of labels, whatever is on it; null leaves
    /// it out.
    labels_page_info: Option<Value>,
    /// Files by path (`/images/1`, `/files/1`), for who is signed in or has
    /// their address signed (`?signature=ok`).
    files: HashMap<String, Vec<u8>>,
    /// What to do before the next request whose body has this text is answered.
    before_answer: Vec<(String, Box<dyn FnOnce() + Send>)>,
    requests: Vec<Recorded>,
}

/// The stand-in. Stops when dropped.
pub struct FakeLinear {
    pub endpoints: Endpoints,
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    port: u16,
}

/// Default workflow states for a team in [`FakeLinear`].
pub fn default_team_states(team_key: &str) -> Vec<Value> {
    let key = team_key.to_ascii_lowercase();
    vec![
        json!({ "id": format!("state-{key}-backlog"), "name": "Backlog", "type": "backlog", "position": 0.0 }),
        json!({ "id": format!("state-{key}-todo"), "name": "Todo", "type": "unstarted", "position": 1.0 }),
        json!({ "id": format!("state-{key}-in-progress"), "name": "In Progress", "type": "started", "position": 2.0 }),
        json!({ "id": format!("state-{key}-in-review"), "name": "In Review", "type": "started", "position": 3.0 }),
        json!({ "id": format!("state-{key}-done"), "name": "Done", "type": "completed", "position": 4.0 }),
        json!({ "id": format!("state-{key}-canceled"), "name": "Canceled", "type": "canceled", "position": 5.0 }),
    ]
}

/// A comment as Linear's API returns it.
pub fn comment_json(id: &str, author: &str, body: &str, created_at: &str) -> Value {
    json!({
        "id": id,
        "body": body,
        "quotedText": null,
        "createdAt": created_at,
        "resolvedAt": null,
        "user": { "name": author },
        "externalUser": null,
        "botActor": null,
        "parent": null
    })
}

/// A full issue as Linear's API returns it.
pub fn issue_json(identifier: &str, title: &str, description: &str, branch: &str) -> Value {
    let number: u64 = identifier.rsplit('-').next().and_then(|n| n.parse().ok()).unwrap_or(1);
    let team = identifier.split('-').next().unwrap_or("TEM");
    let team_lower = team.to_ascii_lowercase();
    json!({
        "id": format!("id-{identifier}"),
        "identifier": identifier,
        "number": number as f64,
        "title": title,
        "url": format!("https://linear.app/acme/issue/{identifier}/x"),
        "updatedAt": "2026-12-06T10:00:00.000Z",
        "priority": 0,
        "state": { "id": format!("state-{team_lower}-todo"), "name": "Todo", "type": "unstarted" },
        "team": { "id": format!("team-{team_lower}"), "key": team, "name": "Tempest" },
        "assignee": { "name": "Matt" },
        "creator": { "name": "Matt" },
        "labels": { "nodes": [] },
        "description": description,
        "branchName": branch
    })
}

/// An issue as a ptrack server returns it. ptrack guesses its address from
/// the request, here wrongly, so tests see that Tempest makes its own.
pub fn ptrack_issue_json(identifier: &str, title: &str, description: &str, branch: &str) -> Value {
    let mut issue = issue_json(identifier, title, description, branch);
    issue["url"] = json!(format!("https://guessed.example/issue/{identifier}"));
    issue
}

impl FakeLinear {
    /// A stand-in ptrack server. Give it issues of [`ptrack_issue_json`].
    pub fn start_ptrack() -> Self {
        let fake = Self::start();
        fake.state.lock().unwrap().viewer = json!({
            "id": "user-1", "name": "Matt", "email": "",
            "organization": { "name": "ptrack", "urlKey": "ptrack" }
        });
        fake
    }

    /// Its address, as a person would enter it for a ptrack server.
    pub fn address(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Accept this ptrack key, which may do only what `scopes` say.
    pub fn accept_ptrack_key(&self, key: &str, scopes: &[&str]) {
        let mut state = self.state.lock().unwrap();
        state.api_keys.push(key.to_owned());
        state.key_scopes.insert(key.to_owned(), scopes.iter().map(|s| (*s).to_owned()).collect());
    }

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
            oauth_scope: "read,write".into(),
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

    /// Run `action` once, before the next request whose body has `text` is
    /// answered: for something that happens while a client waits. It must not
    /// call this fake.
    pub fn before_answering(&self, text: &str, action: impl FnOnce() + Send + 'static) {
        self.state.lock().unwrap().before_answer.push((text.to_owned(), Box::new(action)));
    }

    /// Answer `issue` and list it in searches.
    pub fn add_issue(&self, issue: Value) {
        let mut state = self.state.lock().unwrap();
        if let Some(team_key) = issue["team"]["key"].as_str() {
            state
                .team_states
                .entry(team_key.to_owned())
                .or_insert_with(|| default_team_states(team_key));
        }
        state.issues.push(issue);
    }

    /// Keep a file: ptrack's images are at `/images/ID`, and Linear's files
    /// under `/files/` ([`Endpoints::files`]).
    pub fn add_file(&self, path: &str, data: &[u8]) {
        self.state.lock().unwrap().files.insert(path.to_owned(), data.to_vec());
    }

    /// Add a comment to an issue identified by its identifier (`TEM-9`) or ID.
    pub fn add_comment(&self, identifier: &str, comment: Value) {
        let mut state = self.state.lock().unwrap();
        let wanted = identifier.to_ascii_uppercase();
        let issue_id = state
            .issues
            .iter()
            .find(|i| {
                i["identifier"].as_str().is_some_and(|id| id.eq_ignore_ascii_case(&wanted))
                    || i["id"].as_str().is_some_and(|id| id.eq_ignore_ascii_case(&wanted))
            })
            .and_then(|i| i["id"].as_str().map(str::to_owned))
            .unwrap_or_else(|| format!("id-{wanted}"));
        state.comments.entry(issue_id).or_default().push(comment);
    }

    /// Force comment reads (`comments(...)`) to fail with `message` (or clear with `None`).
    pub fn set_comments_error(&self, message: Option<&str>) {
        self.state.lock().unwrap().comments_error = message.map(str::to_owned);
    }

    /// Force continuation comment pages (`after != null`) to fail with `message`.
    pub fn set_comments_page_error(&self, message: Option<&str>) {
        self.state.lock().unwrap().comments_page_error = message.map(str::to_owned);
    }

    /// Force comment pagination to repeat the same cursor and page.
    pub fn set_comments_repeat_cursor(&self, repeat: bool) {
        self.state.lock().unwrap().comments_repeat_cursor = repeat;
    }

    /// Force comment reads to ignore `$first` and return all comments in one final page.
    pub fn set_comments_ignore_limit(&self, ignore: bool) {
        self.state.lock().unwrap().comments_ignore_limit = ignore;
    }

    /// Force further pages of an issue's labels to fail with `message`, after
    /// answering `answered` more (or clear with `None`).
    pub fn set_labels_page_error(&self, error: Option<(usize, &str)>) {
        self.state.lock().unwrap().labels_page_error =
            error.map(|(answered, message)| (answered, message.to_owned()));
    }

    /// Give every page of labels this `pageInfo`, whatever is on it. Null
    /// leaves it out.
    pub fn set_labels_page_info(&self, page_info: Value) {
        self.state.lock().unwrap().labels_page_info = Some(page_info);
    }

    /// Replace the workflow states for `team_key`.
    pub fn set_team_states(&self, team_key: &str, states: Vec<Value>) {
        self.state.lock().unwrap().team_states.insert(team_key.to_owned(), states);
    }

    /// Current status name of an issue in the fake, by identifier.
    pub fn issue_state(&self, identifier: &str) -> Option<String> {
        let wanted = identifier.to_ascii_uppercase();
        self.state
            .lock()
            .unwrap()
            .issues
            .iter()
            .find(|i| i["identifier"].as_str().is_some_and(|id| id.eq_ignore_ascii_case(&wanted)))
            .and_then(|i| i["state"]["name"].as_str().map(str::to_owned))
    }

    /// Change an issue's status directly (e.g. simulating another user or machine).
    pub fn set_issue_state(&self, identifier: &str, state_name: &str) {
        let wanted = identifier.to_ascii_uppercase();
        let mut state = self.state.lock().unwrap();
        let team_key = state
            .issues
            .iter()
            .find(|i| i["identifier"].as_str().is_some_and(|id| id.eq_ignore_ascii_case(&wanted)))
            .and_then(|i| i["team"]["key"].as_str().map(str::to_owned));
        let Some(team_key) = team_key else {
            return;
        };
        let states = state
            .team_states
            .entry(team_key.clone())
            .or_insert_with(|| default_team_states(&team_key))
            .clone();
        let found = states
            .into_iter()
            .find(|s| s["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(state_name)))
            .unwrap_or_else(|| {
                json!({
                    "id": format!("state-{}-{}", team_key.to_ascii_lowercase(), state_name.to_ascii_lowercase().replace(' ', "-")),
                    "name": state_name,
                    "type": "started"
                })
            });
        if let Some(issue) = state
            .issues
            .iter_mut()
            .find(|i| i["identifier"].as_str().is_some_and(|id| id.eq_ignore_ascii_case(&wanted)))
        {
            issue["state"] = found;
        }
    }

    /// Configure the OAuth scope granted by `/oauth/token` (default `"read,write"`).
    pub fn set_oauth_scope(&self, scope: &str) {
        self.state.lock().unwrap().oauth_scope = scope.to_owned();
    }

    /// Force `issueUpdate` mutations to fail with `message` (or clear with `None`).
    pub fn set_update_error(&self, message: Option<&str>) {
        self.state.lock().unwrap().update_error = message.map(str::to_owned);
    }

    /// Force claim-attachment verification reads (`attachments(...)`) to fail.
    pub fn set_attachment_read_error(&self, message: Option<&str>) {
        self.state.lock().unwrap().attachment_read_error = message.map(str::to_owned);
    }

    /// Force `attachmentDelete` mutations to fail with `message` (or clear with `None`).
    pub fn set_attachment_delete_error(&self, message: Option<&str>) {
        self.state.lock().unwrap().attachment_delete_error = message.map(str::to_owned);
    }

    /// Return the current Tempest claim ID attached to `identifier`, if any.
    pub fn attachment_claim_id(&self, identifier: &str) -> Option<String> {
        let wanted = identifier.to_ascii_uppercase();
        let state = self.state.lock().unwrap();
        let issue_id = state
            .issues
            .iter()
            .find(|i| i["identifier"].as_str().is_some_and(|id| id.eq_ignore_ascii_case(&wanted)))
            .and_then(|i| i["id"].as_str())?;
        state
            .attachments
            .get(issue_id)?
            .iter()
            .find(|att| att["url"].as_str() == Some(crate::api::CLAIM_ATTACHMENT_URL))
            .and_then(|att| att["metadata"]["claimId"].as_str().map(str::to_owned))
    }

    /// Simulate another Tempest instance overwriting the claim attachment for
    /// `identifier` right after the next `attachmentCreate` on it.
    pub fn set_competing_claim(&self, identifier: &str, other_instance: &str, other_claim: &str) {
        self.state.lock().unwrap().competing_claims.insert(
            identifier.to_ascii_uppercase(),
            (other_instance.to_owned(), other_claim.to_owned()),
        );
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
    while let Some(at) =
        state.before_answer.iter().position(|(text, _)| body.contains(text.as_str()))
    {
        let (_, action) = state.before_answer.remove(at);
        action();
    }
    let (file, query) = path.split_once('?').unwrap_or((&path, ""));
    if file.starts_with("/images/") || file.starts_with("/files/") {
        let allowed = query == "signature=ok" || is_authorized(&state, authorization.as_deref());
        let (status, data) = match state.files.get(file) {
            _ if !allowed => (401, b"{}".to_vec()),
            Some(data) => (200, data.clone()),
            None => (404, b"{}".to_vec()),
        };
        drop(state);
        let mut stream = stream;
        let _ = write!(
            stream,
            "HTTP/1.1 {status} Answer\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            data.len()
        );
        let _ = stream.write_all(&data);
        return;
    }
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

fn is_authorized(state: &State, authorization: Option<&str>) -> bool {
    match authorization {
        Some(value) if value.starts_with("Bearer ") => value[7..] == state.access_token,
        Some(value) => state.api_keys.iter().any(|key| key == value),
        None => false,
    }
}

fn graphql(state: &mut State, authorization: Option<&str>, body: &str) -> (u16, Value) {
    if !is_authorized(state, authorization) {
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
    let (scope, permission) = if query.trim_start().starts_with("mutation") {
        ("issues:create", "Create and update issues")
    } else {
        ("read", "Read")
    };
    if let Some(scopes) = authorization.and_then(|key| state.key_scopes.get(key))
        && !scopes.iter().any(|own| own == scope)
    {
        let message = format!(
            "This API key isn't allowed to do that. It needs the permission \"{permission}\"."
        );
        return (
            200,
            json!({ "data": null, "errors": [{ "message": message, "extensions": { "code": "FORBIDDEN" } }] }),
        );
    }
    if query.contains("attachmentCreate(") {
        let is_oauth = authorization.is_some_and(|v| v.starts_with("Bearer "));
        if is_oauth
            && !state
                .oauth_scope
                .split(|c: char| c.is_whitespace() || c == ',')
                .any(|s| s == "write")
        {
            return (
                403,
                json!({ "errors": [{ "message": "Missing write scope", "extensions": { "code": "FORBIDDEN" } }] }),
            );
        }
        let input = &request["variables"]["input"];
        let wanted = input["issueId"].as_str().unwrap_or_default();
        let Some((issue_id, identifier)) = state
            .issues
            .iter()
            .find(|i| {
                i["id"].as_str() == Some(wanted)
                    || i["identifier"].as_str().is_some_and(|id| id.eq_ignore_ascii_case(wanted))
            })
            .and_then(|i| {
                Some((i["id"].as_str()?.to_owned(), i["identifier"].as_str()?.to_ascii_uppercase()))
            })
        else {
            return (200, json!({ "errors": [{ "message": "Entity not found: Issue" }] }));
        };
        let url = input["url"].as_str().unwrap_or_default().to_owned();
        let title = input["title"].as_str().unwrap_or_default().to_owned();
        let subtitle = input["subtitle"].as_str().unwrap_or_default().to_owned();
        let metadata = input["metadata"].clone();
        let next_id = {
            state.next_attachment_id += 1;
            format!("att-{}", state.next_attachment_id)
        };
        let list = state.attachments.entry(issue_id.clone()).or_default();
        let saved = if let Some(existing) =
            list.iter_mut().find(|att| att["url"].as_str() == Some(url.as_str()))
        {
            existing["title"] = json!(title);
            existing["subtitle"] = json!(subtitle);
            existing["metadata"] = metadata;
            existing.clone()
        } else {
            let created = json!({
                "id": next_id,
                "url": url,
                "title": title,
                "subtitle": subtitle,
                "metadata": metadata,
            });
            list.push(created.clone());
            created
        };
        // If a test armed a competing writer on this issue, overwrite the
        // stored attachment metadata immediately after returning our reply.
        if let Some((other_instance, other_claim)) = state.competing_claims.remove(&identifier)
            && let Some(list) = state.attachments.get_mut(&issue_id)
            && let Some(att) = list
                .iter_mut()
                .find(|att| att["url"].as_str() == Some(crate::api::CLAIM_ATTACHMENT_URL))
        {
            att["metadata"] = json!({
                "claimId": other_claim,
                "instanceId": other_instance,
            });
        }
        return (
            200,
            json!({ "data": { "attachmentCreate": { "success": true, "attachment": saved } } }),
        );
    }
    if query.contains("attachmentDelete(") {
        if let Some(error) = &state.attachment_delete_error {
            return (200, json!({ "errors": [{ "message": error }] }));
        }
        let wanted = request["variables"]["id"].as_str().unwrap_or_default();
        let mut removed = false;
        for list in state.attachments.values_mut() {
            let before = list.len();
            list.retain(|att| att["id"].as_str() != Some(wanted));
            if list.len() != before {
                removed = true;
            }
        }
        return (200, json!({ "data": { "attachmentDelete": { "success": removed } } }));
    }
    if query.contains("issueUpdate(") {
        let is_oauth = authorization.is_some_and(|v| v.starts_with("Bearer "));
        if is_oauth
            && !state
                .oauth_scope
                .split(|c: char| c.is_whitespace() || c == ',')
                .any(|s| s == "write")
        {
            return (
                403,
                json!({ "errors": [{ "message": "Missing write scope", "extensions": { "code": "FORBIDDEN" } }] }),
            );
        }
        if let Some(error) = &state.update_error {
            return (200, json!({ "errors": [{ "message": error }] }));
        }
        let wanted = request["variables"]["id"].as_str().unwrap_or_default();
        let state_id = request["variables"]["stateId"].as_str().unwrap_or_default();
        let Some(issue_idx) = state.issues.iter().position(|i| {
            i["id"].as_str() == Some(wanted)
                || i["identifier"].as_str().is_some_and(|id| id.eq_ignore_ascii_case(wanted))
        }) else {
            return (200, json!({ "errors": [{ "message": "Entity not found: Issue" }] }));
        };
        let team_key = state.issues[issue_idx]["team"]["key"].as_str().unwrap_or("TEM").to_owned();
        let team_states = state
            .team_states
            .entry(team_key.clone())
            .or_insert_with(|| default_team_states(&team_key))
            .clone();
        let Some(new_state) = team_states.into_iter().find(|s| s["id"].as_str() == Some(state_id))
        else {
            return (
                200,
                json!({ "errors": [{ "message": format!("Workflow state {state_id} not found for team {team_key}") }] }),
            );
        };
        state.issues[issue_idx]["state"] = new_state;
        let updated = with_label_page(state, &request, &state.issues[issue_idx]);
        return (200, json!({ "data": { "issueUpdate": { "success": true, "issue": updated } } }));
    }
    if query.contains("workflowStates(") {
        let mut keys: Vec<String> = state.team_states.keys().cloned().collect();
        if keys.is_empty() {
            keys.push("TEM".to_owned());
        }
        keys.sort();
        let mut all_states: Vec<Value> = Vec::new();
        for key in keys {
            let team_id = format!("team-{}", key.to_ascii_lowercase());
            let states =
                state.team_states.get(&key).cloned().unwrap_or_else(|| default_team_states(&key));
            for mut st in states {
                st["team"] = json!({ "id": team_id });
                all_states.push(st);
            }
        }
        let first = request["variables"]["first"].as_u64().unwrap_or(100) as usize;
        let start: usize =
            request["variables"]["after"].as_str().and_then(|a| a.parse().ok()).unwrap_or(0);
        let end = (start + first).min(all_states.len());
        let more = end < all_states.len();
        return (
            200,
            json!({ "data": { "workflowStates": {
                "nodes": all_states[start.min(end)..end],
                "pageInfo": { "hasNextPage": more, "endCursor": more.then(|| end.to_string()) }
            } } }),
        );
    }
    if query.contains("teams(") {
        let mut keys: Vec<String> = state.team_states.keys().cloned().collect();
        if keys.is_empty() {
            keys.push("TEM".to_owned());
        }
        keys.sort();
        let nodes: Vec<Value> = keys
            .into_iter()
            .map(|key| {
                let states = state
                    .team_states
                    .get(&key)
                    .cloned()
                    .unwrap_or_else(|| default_team_states(&key));
                let name = state
                    .issues
                    .iter()
                    .find(|i| i["team"]["key"].as_str() == Some(key.as_str()))
                    .and_then(|i| i["team"]["name"].as_str())
                    .unwrap_or(&key)
                    .to_owned();
                json!({
                    "id": format!("team-{}", key.to_ascii_lowercase()),
                    "key": key,
                    "name": name,
                    "states": { "nodes": states }
                })
            })
            .collect();
        let first = request["variables"]["first"].as_u64().unwrap_or(50) as usize;
        let start: usize =
            request["variables"]["after"].as_str().and_then(|a| a.parse().ok()).unwrap_or(0);
        let end = (start + first).min(nodes.len());
        let more = end < nodes.len();
        return (
            200,
            json!({ "data": { "teams": {
                "nodes": nodes[start.min(end)..end],
                "pageInfo": { "hasNextPage": more, "endCursor": more.then(|| end.to_string()) }
            } } }),
        );
    }
    if query.contains("labels(")
        && let Some((answered, error)) = &mut state.labels_page_error
    {
        if *answered == 0 {
            return (200, json!({ "errors": [{ "message": error }] }));
        }
        *answered -= 1;
    }
    if query.contains("issue(id") {
        let wanted = request["variables"]["id"].as_str().unwrap_or_default().to_ascii_uppercase();
        return match state.issues.iter().find(|i| {
            i["identifier"].as_str().is_some_and(|id| id.eq_ignore_ascii_case(&wanted))
                || i["id"].as_str().is_some_and(|id| id.eq_ignore_ascii_case(&wanted))
        }) {
            Some(issue) => {
                let mut issue = with_label_page(state, &request, issue);
                if query.contains("states(") {
                    let team_key = issue["team"]["key"].as_str().unwrap_or("TEM").to_owned();
                    let states = state
                        .team_states
                        .get(&team_key)
                        .cloned()
                        .unwrap_or_else(|| default_team_states(&team_key));
                    issue["team"]["states"] = json!({ "nodes": states });
                }
                if query.contains("attachments(") {
                    if let Some(error) = &state.attachment_read_error {
                        return (200, json!({ "errors": [{ "message": error }] }));
                    }
                    let issue_id = issue["id"].as_str().unwrap_or_default();
                    let nodes = state.attachments.get(issue_id).cloned().unwrap_or_default();
                    issue["attachments"] = json!({ "nodes": nodes });
                }
                if query.contains("comments(") {
                    if let Some(error) = &state.comments_error {
                        return (200, json!({ "errors": [{ "message": error }] }));
                    }
                    let after_cursor = request["variables"]["after"].as_str();
                    if after_cursor.is_some()
                        && let Some(error) = &state.comments_page_error
                    {
                        return (200, json!({ "errors": [{ "message": error }] }));
                    }
                    let issue_id = issue["id"].as_str().unwrap_or_default();
                    let mut all = state.comments.get(issue_id).cloned().unwrap_or_default();
                    // Linear's `comments(orderBy: createdAt)` returns newest first.
                    all.sort_by(|a, b| {
                        b["createdAt"]
                            .as_str()
                            .unwrap_or_default()
                            .cmp(a["createdAt"].as_str().unwrap_or_default())
                    });
                    if state.comments_ignore_limit {
                        issue["comments"] = json!({
                            "nodes": all,
                            "pageInfo": { "hasNextPage": false, "endCursor": null }
                        });
                    } else {
                        let first = request["variables"]["first"].as_u64().unwrap_or(50) as usize;
                        let start: usize = after_cursor.and_then(|a| a.parse().ok()).unwrap_or(0);
                        let end = (start + first).min(all.len());
                        let more = end < all.len();
                        let end_cursor = if state.comments_repeat_cursor && more {
                            Some(after_cursor.unwrap_or("cursor-stuck").to_owned())
                        } else {
                            more.then(|| end.to_string())
                        };
                        issue["comments"] = json!({
                            "nodes": all[start.min(end)..end],
                            "pageInfo": { "hasNextPage": more, "endCursor": end_cursor }
                        });
                    }
                }
                (200, json!({ "data": { "issue": issue } }))
            }
            None => (200, json!({ "errors": [{ "message": "Entity not found: Issue" }] })),
        };
    }
    if query.contains("issues(") {
        // Cursors are offsets, as text.
        let filter = &request["variables"]["filter"];
        let viewer_name = state.viewer["name"].as_str().unwrap_or("Matt");
        let filtered: Vec<Value> = state
            .issues
            .iter()
            .filter(|issue| matches_filter(issue, filter, viewer_name))
            .map(|issue| with_label_page(state, &request, issue))
            .collect();
        let first = request["variables"]["first"].as_u64().unwrap_or(50) as usize;
        let start: usize =
            request["variables"]["after"].as_str().and_then(|a| a.parse().ok()).unwrap_or(0);
        let end = (start + first).min(filtered.len());
        let more = end < filtered.len();
        return (
            200,
            json!({ "data": { "issues": {
                "nodes": filtered[start.min(end)..end],
                "pageInfo": { "hasNextPage": more, "endCursor": more.then(|| end.to_string()) }
            } } }),
        );
    }
    (200, json!({ "errors": [{ "message": "unknown query" }] }))
}

/// `issue` with the labels `request` gets: a page of them, the first 50 unless
/// it says otherwise, and whether there are more only if it asks.
fn with_label_page(state: &State, request: &Value, issue: &Value) -> Value {
    let mut issue = issue.clone();
    let query = request["query"].as_str().unwrap_or_default();
    let (first, after) = if query.contains("labels(") {
        (request["variables"]["first"].as_u64(), request["variables"]["after"].as_str())
    } else {
        (None, None)
    };
    let all = issue["labels"]["nodes"].as_array().cloned().unwrap_or_default();
    let start = after.and_then(|a| a.parse().ok()).unwrap_or(0).min(all.len());
    let end = (start + first.unwrap_or(50) as usize).min(all.len());
    issue["labels"] = json!({ "nodes": all[start..end] });
    if query.contains("nodes { name } pageInfo") {
        let more = end < all.len();
        let page_info = state.labels_page_info.clone().unwrap_or_else(
            || json!({ "hasNextPage": more, "endCursor": more.then(|| end.to_string()) }),
        );
        if !page_info.is_null() {
            issue["labels"]["pageInfo"] = page_info;
        }
    }
    issue
}

fn matches_filter(issue: &Value, filter: &Value, viewer_name: &str) -> bool {
    let Some(obj) = filter.as_object() else {
        return true;
    };
    if obj.is_empty() {
        return true;
    }
    for (key, value) in obj {
        let matched = match key.as_str() {
            "and" => value
                .as_array()
                .is_none_or(|parts| parts.iter().all(|p| matches_filter(issue, p, viewer_name))),
            "or" => value
                .as_array()
                .is_none_or(|parts| parts.iter().any(|p| matches_filter(issue, p, viewer_name))),
            "assignee" => {
                if value["null"].as_bool() == Some(true) {
                    issue["assignee"].is_null()
                } else if value["isMe"]["eq"].as_bool() == Some(true) {
                    issue["assignee"]["name"].as_str() == Some(viewer_name)
                } else {
                    true
                }
            }
            "creator" => {
                if value["isMe"]["eq"].as_bool() == Some(true) {
                    issue["creator"]["name"].as_str() == Some(viewer_name)
                } else {
                    true
                }
            }
            "state" => {
                let mut ok = true;
                if let Some(nin) = value["type"]["nin"].as_array() {
                    let kind = issue["state"]["type"].as_str().unwrap_or_default();
                    ok &= !nin.iter().any(|v| v.as_str() == Some(kind));
                }
                if let Some(in_types) = value["type"]["in"].as_array() {
                    let kind = issue["state"]["type"].as_str().unwrap_or_default();
                    ok &= in_types.iter().any(|v| v.as_str() == Some(kind));
                }
                if let Some(in_names) = value["name"]["in"].as_array() {
                    let name = issue["state"]["name"].as_str().unwrap_or_default();
                    // Linear's `StringComparator.in` is case-sensitive.
                    ok &= in_names.iter().any(|v| v.as_str() == Some(name));
                }
                if let Some(eq_ci) = value["name"]["eqIgnoreCase"].as_str() {
                    let name = issue["state"]["name"].as_str().unwrap_or_default();
                    ok &= name.to_lowercase() == eq_ci.to_lowercase();
                }
                ok
            }
            "team" => {
                if let Some(keys) = value["key"]["in"].as_array() {
                    let team_key = issue["team"]["key"].as_str().unwrap_or_default();
                    keys.iter()
                        .any(|v| v.as_str().is_some_and(|k| k.eq_ignore_ascii_case(team_key)))
                } else {
                    true
                }
            }
            "labels" => {
                if let Some(names) = value["some"]["name"]["in"].as_array() {
                    let issue_labels = issue["labels"]["nodes"].as_array();
                    issue_labels.is_some_and(|nodes| {
                        nodes.iter().any(|node| {
                            node["name"].as_str().is_some_and(|l| {
                                names.iter().any(|want| {
                                    want.as_str().is_some_and(|w| w.eq_ignore_ascii_case(l))
                                })
                            })
                        })
                    })
                } else {
                    true
                }
            }
            "priority" => {
                if let Some(priorities) = value["in"].as_array() {
                    let p = issue["priority"].as_u64().unwrap_or(0);
                    priorities.iter().any(|v| v.as_u64() == Some(p))
                } else {
                    true
                }
            }
            "title" => {
                if let Some(needle) = value["containsIgnoreCase"].as_str() {
                    issue["title"]
                        .as_str()
                        .unwrap_or_default()
                        .to_ascii_lowercase()
                        .contains(&needle.to_ascii_lowercase())
                } else {
                    true
                }
            }
            _ => true,
        };
        if !matched {
            return false;
        }
    }
    true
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
        // With everything that was sent, as a server might.
        let description = format!("grant is not valid: {body}");
        return (400, json!({ "error": "invalid_grant", "error_description": description }));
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
            "scope": state.oauth_scope,
            "refresh_token": state.refresh_token
        }),
    )
}
