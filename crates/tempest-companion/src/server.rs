//! The companion API's routes (`docs/companion-api.md`). `listen` serves
//! them over TLS; nothing here listens.
//!
//! Every request passes `gate` before it is routed: without a live
//! session only `hello`, `pair` and the two `auth` calls go any further.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Extension, Path, Query, Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::error::RecvError;

use crate::agents::{Agents, HISTORY_LINES};
use crate::api::{
    API_VERSIONS, AgentHistory, AgentList, AgentScreen, ApiError, ChallengeReply,
    CreateWorktreeRequest, ErrorReply, Event, FEATURES, Hello, InputReply, InterruptRequest,
    KeyRequest, LaunchOptions, LaunchRequest, NotificationKey, NotificationLog, Notifications,
    NotificationsRequest, PairReply, PairRequest, SeenReply, SeenRequest, SendRequest,
    SessionReply, SessionRequest, StartReply, StartState, TerminalList, WorktreeList,
};
use crate::auth::{Auth, Granted};
use crate::hub::Hub;
use crate::listen::Conn;
use crate::notify::{Notifier, Refused};
use crate::once::{Once, Refusal, is_id};
use crate::screen::exact;
use crate::start::Starts;
use crate::stream::{self, Streams};

/// How often a quiet event stream says it is still there.
pub const HEARTBEAT: Duration = Duration::from_secs(15);
/// A phone that asked for an agent's screen, or did something to it, is
/// taken to have it in front of the user for this long.
pub const LOOKING_FOR: Duration = Duration::from_secs(5);
/// The most a request's body may hold.
pub const MAX_BODY: usize = 16 * 1024;
/// The WebSocket close code for "the session this was opened under has
/// ended".
pub const SESSION_ENDED: u16 = 4401;

pub struct Companion {
    pub hub: Arc<Hub>,
    pub auth: Arc<Auth>,
    pub agents: Arc<Agents>,
    /// The live terminals phones watch.
    pub streams: Arc<Streams>,
    /// What phones asked to have typed, so that nothing is typed twice.
    pub asked: Once<Outcome>,
    /// Agents started and worktrees made for phones, each once.
    pub starts: Arc<Starts>,
    /// What tells phones that are not open.
    pub notifier: Arc<Notifier>,
    pub heartbeat: Duration,
}

/// What came of typing something. What `interrupt` saw, if it was that.
pub type Outcome = Result<Option<bool>, Failure>;

/// An error reply with a stable `kind`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure(pub StatusCode, pub &'static str, pub String);

impl From<Refused> for Failure {
    fn from(refused: Refused) -> Failure {
        match refused {
            Refused::Wrong(message) => bad_request(message),
            Refused::Failed(message) => {
                Failure(StatusCode::INTERNAL_SERVER_ERROR, "internal", message)
            }
        }
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let Failure(status, kind, message) = self;
        (status, Json(ErrorReply { error: ApiError { kind: kind.into(), message } }))
            .into_response()
    }
}

/// What `hello` says. The exact version is for those entitled to it: a
/// caller on this Mac (the app's update check) or one with a session.
pub fn hello(with_version: bool, shell_input: Option<bool>) -> Hello {
    Hello {
        shell_input,
        name: "tempest-companion".into(),
        version: if with_version { env!("CARGO_PKG_VERSION").into() } else { String::new() },
        api_versions: API_VERSIONS.iter().map(|v| (*v).to_owned()).collect(),
        features: FEATURES.iter().map(|f| (*f).to_owned()).collect(),
    }
}

/// What answers without a session. Everything else, unknown paths
/// included, is refused before it is routed.
const OPEN: &[(&str, &str)] = &[
    ("GET", "/v1/hello"),
    ("POST", "/v1/pair"),
    ("POST", "/v1/auth/challenge"),
    ("POST", "/v1/auth/session"),
];

pub fn router(companion: Arc<Companion>) -> Router {
    Router::new()
        .route("/v1/hello", get(say_hello))
        .route("/v1/pair", post(pair))
        .route("/v1/auth/challenge", post(challenge))
        .route("/v1/auth/session", post(session))
        .route("/v1/worktrees", get(worktrees).post(create_worktree))
        .route("/v1/agents", get(agents).post(launch_agent))
        .route("/v1/launch-options", get(launch_options))
        .route("/v1/terminals", get(terminals))
        .route("/v1/events", get(events))
        .route("/v1/terminals/{id}/stream", get(terminal_stream))
        .route("/v1/agents/{id}/screen", get(agent_screen))
        .route("/v1/agents/{id}/history", get(agent_history))
        .route("/v1/agents/{id}/send", post(send_message))
        .route("/v1/agents/{id}/keys", post(press_key))
        .route("/v1/agents/{id}/interrupt", post(interrupt))
        .route("/v1/agents/{id}/seen", post(mark_seen))
        .route("/v1/notifications", get(notifications).post(change_notifications))
        .route("/v1/notifications/key", get(notification_key))
        .route("/v1/notifications/log", get(notification_log))
        .fallback(|| async {
            Failure(StatusCode::NOT_FOUND, "not_found", "No such endpoint".into())
        })
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(axum::middleware::from_fn_with_state(companion.clone(), gate))
        .with_state(companion)
}

/// The one place a request is let in or turned away.
async fn gate(
    State(companion): State<Arc<Companion>>,
    mut request: Request,
    next: Next,
) -> Response {
    let open = OPEN.iter().any(|(method, path)| {
        request.method() == Method::from_bytes(method.as_bytes()).expect("a method")
            && request.uri().path() == *path
    });
    if !open {
        match companion.auth.authorize(request.headers()) {
            Ok(granted) => drop(request.extensions_mut().insert(granted)),
            Err(failure) => return failure.into_response(),
        }
    }
    next.run(request).await
}

fn bad_request(message: String) -> Failure {
    Failure(StatusCode::BAD_REQUEST, "bad_request", message)
}

/// A body that is not the JSON asked for. One that is too large keeps
/// its own status (413).
fn bad_body(rejection: JsonRejection) -> Failure {
    let status = match rejection.status() {
        StatusCode::PAYLOAD_TOO_LARGE => StatusCode::PAYLOAD_TOO_LARGE,
        _ => StatusCode::BAD_REQUEST,
    };
    Failure(status, "bad_request", rejection.body_text())
}

async fn say_hello(
    State(companion): State<Arc<Companion>>,
    Extension(conn): Extension<Conn>,
    headers: HeaderMap,
) -> Json<Hello> {
    let session = companion.auth.authorize(&headers).is_ok();
    // What a phone may type is told to phones, not to whoever asks.
    let shell_input = session.then(|| companion.agents.shell_input());
    Json(hello(session || conn.peer.ip().is_loopback(), shell_input))
}

async fn pair(
    State(companion): State<Arc<Companion>>,
    Extension(conn): Extension<Conn>,
    body: Result<Json<PairRequest>, JsonRejection>,
) -> Result<Json<PairReply>, Failure> {
    let Json(request) = body.map_err(bad_body)?;
    companion.auth.pair(request, conn.peer.ip()).await.map(Json)
}

async fn challenge(
    State(companion): State<Arc<Companion>>,
) -> Result<Json<ChallengeReply>, Failure> {
    companion.auth.challenge().map(Json)
}

async fn session(
    State(companion): State<Arc<Companion>>,
    body: Result<Json<SessionRequest>, JsonRejection>,
) -> Result<Json<SessionReply>, Failure> {
    let Json(request) = body.map_err(bad_body)?;
    companion.auth.open_session(&request).map(Json)
}

fn require_core(companion: &Companion) -> Result<(), Failure> {
    if companion.hub.is_connected() {
        Ok(())
    } else {
        Err(Failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "herdr_core_unavailable",
            "herdr-core is not running, so no agents can be listed".into(),
        ))
    }
}

async fn worktrees(State(companion): State<Arc<Companion>>) -> Result<Json<WorktreeList>, Failure> {
    require_core(&companion)?;
    Ok(Json(WorktreeList { worktrees: companion.hub.worktrees() }))
}

async fn agents(State(companion): State<Arc<Companion>>) -> Result<Json<AgentList>, Failure> {
    require_core(&companion)?;
    Ok(Json(AgentList { agents: companion.hub.agents() }))
}

async fn terminals(State(companion): State<Arc<Companion>>) -> Result<Json<TerminalList>, Failure> {
    require_core(&companion)?;
    Ok(Json(TerminalList { terminals: companion.hub.terminals() }))
}

type Id = Result<Path<String>, PathRejection>;

fn agent_id(id: Id) -> Result<String, Failure> {
    id.map(|Path(id)| id).map_err(|_| bad_request("That is not an agent's id".into()))
}

/// Ask herdr-core something, off the threads that serve.
async fn ask<T: Send + 'static>(
    companion: &Companion,
    question: impl FnOnce(&Agents) -> Result<T, Failure> + Send + 'static,
) -> Result<Json<T>, Failure> {
    let agents = companion.agents.clone();
    match tokio::task::spawn_blocking(move || question(&agents)).await {
        Ok(answer) => answer.map(Json),
        Err(_) => Err(Failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Something went wrong in the daemon".into(),
        )),
    }
}

#[derive(Deserialize)]
struct Since {
    since: Option<String>,
}

async fn agent_screen(
    State(companion): State<Arc<Companion>>,
    id: Id,
    query: Result<Query<Since>, QueryRejection>,
) -> Result<Json<AgentScreen>, Failure> {
    let id = agent_id(id)?;
    let Query(query) = query.map_err(|rejection| bad_request(rejection.body_text()))?;
    let hub = companion.hub.clone();
    ask(&companion, move |agents| {
        let screen = agents.screen(&id, query.since.as_deref())?;
        // It asks again every second or so while it shows it.
        hub.looked_at(&id, LOOKING_FOR);
        Ok(screen)
    })
    .await
}

#[derive(Deserialize)]
struct Lines {
    lines: Option<usize>,
}

async fn agent_history(
    State(companion): State<Arc<Companion>>,
    id: Id,
    query: Result<Query<Lines>, QueryRejection>,
) -> Result<Json<AgentHistory>, Failure> {
    let id = agent_id(id)?;
    let Query(query) = query.map_err(|rejection| bad_request(rejection.body_text()))?;
    let lines = query.lines.unwrap_or(HISTORY_LINES);
    ask(&companion, move |agents| agents.history(&id, lines)).await
}

async fn mark_seen(
    State(companion): State<Arc<Companion>>,
    id: Id,
    body: Result<Json<SeenRequest>, JsonRejection>,
) -> Result<Json<SeenReply>, Failure> {
    let id = agent_id(id)?;
    let Json(request) = body.map_err(bad_body)?;
    let hub = companion.hub.clone();
    ask(&companion, move |agents| {
        let seen = agents.seen(&id, request.turn)?;
        hub.looked_at(&id, LOOKING_FOR);
        Ok(seen)
    })
    .await
}

/// Type something, once: whatever of this phone's has `request_id` and
/// asks for `asked`.
async fn type_once(
    companion: &Companion,
    granted: &Granted,
    epoch: &str,
    request_id: String,
    asked: &[&str],
    work: impl FnOnce(&Agents) -> Outcome + Send + 'static,
) -> Result<Json<InputReply>, Failure> {
    check_request(companion, &request_id, epoch, "typed")?;
    let (agents, hub, id) = (companion.agents.clone(), companion.hub.clone(), asked[0].to_owned());
    let typing = async move {
        hub.looked_at(&id, LOOKING_FOR);
        tokio::task::spawn_blocking(move || work(&agents))
            .await
            .unwrap_or_else(|_| Err(unknown_outcome()))
    };
    let done = companion.asked.run(&granted.phone_id, &request_id, exact(asked), typing).await;
    match done {
        Ok((outcome, repeated)) => {
            outcome.map(|stopped| Json(InputReply { request_id, repeated, stopped }))
        }
        Err(Refusal::Unknown) => Err(unknown_outcome()),
        Err(refusal) => Err(refusal.failure("typed")),
    }
}

/// Whether a request that is to be `done` once can be.
fn check_request(
    companion: &Companion,
    request_id: &str,
    epoch: &str,
    done: &str,
) -> Result<(), Failure> {
    if !is_id(request_id) {
        return Err(bad_request(format!(
            "requestId must be 8 to 64 letters, digits, - and _, and new for each thing {done}"
        )));
    }
    // What an earlier run of the daemon did, this one does not know.
    if epoch != companion.hub.epoch() {
        return Err(Failure(
            StatusCode::CONFLICT,
            "epoch_changed",
            format!("The daemon has started again since; nothing was {done} for this request"),
        ));
    }
    Ok(())
}

impl Refusal {
    /// The error for work that is to be `done` once.
    pub(crate) fn failure(self, done: &str) -> Failure {
        match self {
            Refusal::Unknown => Failure(
                StatusCode::CONFLICT,
                "delivery_unknown",
                format!("It may or may not have been {done}"),
            ),
            Refusal::Reused => Failure(
                StatusCode::CONFLICT,
                "request_id_reused",
                "This requestId was used for something else".into(),
            ),
            Refusal::TooBusy => Failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "too_busy",
                format!("This phone has too much waiting to be {done}"),
            ),
        }
    }
}

async fn launch_options(
    State(companion): State<Arc<Companion>>,
) -> Result<Json<LaunchOptions>, Failure> {
    let starts = companion.starts.clone();
    let asked = tokio::task::spawn_blocking(move || starts.options()).await;
    asked.map(Json).map_err(|_| {
        Failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Something went wrong in the daemon".into(),
        )
    })
}

/// 202 while it is still going on.
fn started(reply: StartReply) -> (StatusCode, Json<StartReply>) {
    let status = match reply.state {
        StartState::Working => StatusCode::ACCEPTED,
        StartState::Done => StatusCode::OK,
    };
    (status, Json(reply))
}

async fn launch_agent(
    State(companion): State<Arc<Companion>>,
    Extension(granted): Extension<Granted>,
    body: Result<Json<LaunchRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<StartReply>), Failure> {
    let Json(request) = body.map_err(bad_body)?;
    check_request(&companion, &request.request_id, &request.epoch, "started")?;
    let asked = exact(&["launch", &serde_json::to_string(&request).unwrap_or_default()]);
    let (id, ended) = (request.request_id.clone(), granted.ended.clone());
    let work = move |starts: &Starts| starts.launch(&request, &ended);
    companion.starts.run(&granted.phone_id, id, asked, work).await.map(started)
}

async fn create_worktree(
    State(companion): State<Arc<Companion>>,
    Extension(granted): Extension<Granted>,
    body: Result<Json<CreateWorktreeRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<StartReply>), Failure> {
    let Json(request) = body.map_err(bad_body)?;
    check_request(&companion, &request.request_id, &request.epoch, "started")?;
    let asked = exact(&["create", &serde_json::to_string(&request).unwrap_or_default()]);
    let (id, ended) = (request.request_id.clone(), granted.ended.clone());
    let work = move |starts: &Starts| starts.create(&request, &ended);
    companion.starts.run(&granted.phone_id, id, asked, work).await.map(started)
}

/// Ask the notifier, which reads files and may wait a moment.
async fn ask_notifier<T: Send + 'static>(
    companion: &Companion,
    question: impl FnOnce(&Notifier) -> Result<T, Failure> + Send + 'static,
) -> Result<Json<T>, Failure> {
    let notifier = companion.notifier.clone();
    match tokio::task::spawn_blocking(move || question(&notifier)).await {
        Ok(answer) => answer.map(Json),
        Err(_) => Err(Failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Something went wrong in the daemon".into(),
        )),
    }
}

async fn notifications(
    State(companion): State<Arc<Companion>>,
) -> Result<Json<Notifications>, Failure> {
    ask_notifier(&companion, |notifier| Ok(notifier.settings())).await
}

async fn change_notifications(
    State(companion): State<Arc<Companion>>,
    body: Result<Json<NotificationsRequest>, JsonRejection>,
) -> Result<Json<Notifications>, Failure> {
    let Json(request) = body.map_err(bad_body)?;
    ask_notifier(&companion, move |notifier| {
        notifier.change(&request)?;
        Ok(notifier.settings())
    })
    .await
}

/// The key goes to the phone that asks, by the session it asks in, and
/// into nothing that keeps answers.
async fn notification_key(
    State(companion): State<Arc<Companion>>,
    Extension(granted): Extension<Granted>,
) -> Result<([(axum::http::HeaderName, &'static str); 1], Json<NotificationKey>), Failure> {
    let key =
        ask_notifier(&companion, move |notifier| Ok(notifier.key(&granted.phone_id)?)).await?;
    Ok(([(axum::http::header::CACHE_CONTROL, "no-store")], key))
}

async fn notification_log(
    State(companion): State<Arc<Companion>>,
) -> Result<Json<NotificationLog>, Failure> {
    ask_notifier(&companion, |notifier| Ok(notifier.history())).await
}

fn unknown_outcome() -> Failure {
    Failure(StatusCode::CONFLICT, "delivery_unknown", "It may or may not have been typed".into())
}

async fn send_message(
    State(companion): State<Arc<Companion>>,
    Extension(granted): Extension<Granted>,
    id: Id,
    body: Result<Json<SendRequest>, JsonRejection>,
) -> Result<Json<InputReply>, Failure> {
    let id = agent_id(id)?;
    let Json(SendRequest { request_id, epoch, text }) = body.map_err(bad_body)?;
    let asked = [id.clone(), "send".into(), text.clone()];
    let asked: Vec<&str> = asked.iter().map(String::as_str).collect();
    let ended = granted.ended.clone();
    type_once(&companion, &granted, &epoch, request_id, &asked, move |agents| {
        agents.send(&id, &text, &ended).map(|()| None)
    })
    .await
}

async fn press_key(
    State(companion): State<Arc<Companion>>,
    Extension(granted): Extension<Granted>,
    id: Id,
    body: Result<Json<KeyRequest>, JsonRejection>,
) -> Result<Json<InputReply>, Failure> {
    let id = agent_id(id)?;
    let Json(KeyRequest { request_id, epoch, screen, key }) = body.map_err(bad_body)?;
    let asked = [id.clone(), "keys".into(), screen.clone(), key.name().into()];
    let asked: Vec<&str> = asked.iter().map(String::as_str).collect();
    let ended = granted.ended.clone();
    type_once(&companion, &granted, &epoch, request_id, &asked, move |agents| {
        agents.key(&id, key, &screen, &ended).map(|()| None)
    })
    .await
}

async fn interrupt(
    State(companion): State<Arc<Companion>>,
    Extension(granted): Extension<Granted>,
    id: Id,
    body: Result<Json<InterruptRequest>, JsonRejection>,
) -> Result<Json<InputReply>, Failure> {
    let id = agent_id(id)?;
    let Json(InterruptRequest { request_id, epoch }) = body.map_err(bad_body)?;
    let ended = granted.ended.clone();
    let agent = id.clone();
    type_once(&companion, &granted, &epoch, request_id, &[&id, "interrupt"], move |agents| {
        agents.interrupt(&agent, &ended)
    })
    .await
}

/// `?epoch=…&since=…`: resume after the last event a phone saw.
#[derive(Deserialize, Serialize, Default)]
pub struct Resume {
    pub epoch: Option<String>,
    pub since: Option<u64>,
}

async fn events(
    State(companion): State<Arc<Companion>>,
    Extension(granted): Extension<Granted>,
    Extension(conn): Extension<Conn>,
    resume: Result<Query<Resume>, QueryRejection>,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Result<Response, Failure> {
    let Query(resume) = resume.map_err(|rejection| bad_request(rejection.body_text()))?;
    let upgrade = upgrade.map_err(|_| bad_request("/v1/events is a WebSocket".into()))?;
    Ok(upgrade.on_upgrade(move |socket| stream_events(companion, resume, socket, granted, conn)))
}

/// `?history=…`: lines above the screen to begin with.
#[derive(Deserialize)]
struct History {
    history: Option<u32>,
}

/// One live terminal: its output to the phone, and what the phone types.
async fn terminal_stream(
    State(companion): State<Arc<Companion>>,
    Extension(granted): Extension<Granted>,
    Extension(conn): Extension<Conn>,
    id: Id,
    query: Result<Query<History>, QueryRejection>,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Result<Response, Failure> {
    let id = agent_id(id)?;
    let Query(query) = query.map_err(|rejection| bad_request(rejection.body_text()))?;
    let upgrade = upgrade.map_err(|_| bad_request("A terminal's stream is a WebSocket".into()))?;
    let history = query.history.unwrap_or(0).min(stream::MAX_HISTORY);
    let slot = companion.streams.slot(&granted.phone_id)?;
    // Watched before the answer, so that what cannot be is an ordinary
    // error.
    let (streams, agents, watched) =
        (companion.streams.clone(), companion.agents.clone(), id.clone());
    let opened = tokio::task::spawn_blocking(move || {
        let watching = streams.watch(&watched, history).map_err(stream::Unwatched::failure)?;
        Ok::<_, Failure>((watching, agents.would_refuse(&watched)))
    });
    let (watching, hint) = opened.await.unwrap_or_else(|_| {
        Err(Failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Something went wrong in the daemon".into(),
        ))
    })?;
    let (streams, agents, heartbeat) =
        (companion.streams.clone(), companion.agents.clone(), companion.heartbeat);
    // A phone sends only what it types.
    let upgrade = upgrade.max_message_size(stream::MAX_TYPED).max_frame_size(stream::MAX_TYPED);
    Ok(upgrade.on_upgrade(move |socket| {
        stream::serve(streams, agents, id, socket, granted, conn, heartbeat, watching, hint, slot)
    }))
}

/// Tell the phone its session is over, and why the stream stops.
async fn end_session(mut socket: WebSocket) {
    let frame = CloseFrame { code: SESSION_ENDED, reason: "session ended".into() };
    let _ = socket.send(Message::Close(Some(frame))).await;
}

async fn send(socket: &mut WebSocket, event: &Event) -> bool {
    let Ok(text) = serde_json::to_string(event) else {
        return false;
    };
    socket.send(Message::Text(text.into())).await.is_ok()
}

/// The stream lives no longer than the session it was opened under, the
/// phone's pairing, or the listener it came in through.
async fn stream_events(
    companion: Arc<Companion>,
    resume: Resume,
    mut socket: WebSocket,
    mut granted: Granted,
    mut conn: Conn,
) {
    let since = match (&resume.epoch, resume.since) {
        (Some(epoch), Some(seq)) => Some((epoch.as_str(), seq)),
        _ => None,
    };
    let mut subscription = companion.hub.subscribe(since);
    // The last change this phone was sent, which is what a heartbeat
    // reports: the hub may be further on, with events still queued here.
    let mut last = since.map_or(0, |(_, seq)| seq);
    for event in std::mem::take(&mut subscription.backlog) {
        last = event.seq();
        if !send(&mut socket, &event).await {
            return;
        }
    }
    let mut heartbeat = tokio::time::interval(companion.heartbeat);
    heartbeat.tick().await;
    let session_over = tokio::time::sleep_until(granted.expires.into());
    tokio::pin!(session_over);
    loop {
        tokio::select! {
            // Out of time, the phone was removed, or its network was
            // turned off.
            _ = &mut session_over => return end_session(socket).await,
            _ = granted.ended.changed() => return end_session(socket).await,
            _ = conn.closed.changed() => return end_session(socket).await,
            received = subscription.live.recv() => match received {
                Ok(event) => {
                    last = event.seq();
                    if !send(&mut socket, &event).await {
                        return;
                    }
                }
                // Too slow to keep up: start it again from a snapshot.
                Err(RecvError::Lagged(_)) => {
                    subscription = companion.hub.subscribe(None);
                    for event in std::mem::take(&mut subscription.backlog) {
                        last = event.seq();
                        if !send(&mut socket, &event).await {
                            return;
                        }
                    }
                }
                Err(RecvError::Closed) => return,
            },
            _ = heartbeat.tick() => {
                let beat = Event::Heartbeat { seq: last };
                if !send(&mut socket, &beat).await {
                    return;
                }
            }
            incoming = socket.recv() => match incoming {
                // Nothing is asked of the phone on this stream yet; what it
                // sends is ignored, apart from closing.
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
                Some(Ok(_)) => {}
            },
        }
    }
}
