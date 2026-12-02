//! The companion API over HTTP and WebSocket (`docs/companion-api.md`).
//!
//! For now it is served on localhost with a development token. Pairing
//! and TLS come later (mobile plan, session 4), and until then the daemon
//! refuses to listen anywhere but the loopback address.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::QueryRejection;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::error::RecvError;

use crate::api::{
    API_VERSIONS, AgentList, ApiError, ErrorReply, Event, FEATURES, Hello, WorktreeList,
};
use crate::hub::Hub;

/// How often a quiet event stream says it is still there.
pub const HEARTBEAT: Duration = Duration::from_secs(15);

pub struct Companion {
    pub hub: Arc<Hub>,
    /// The development token every request but `hello` must carry.
    pub token: String,
    pub heartbeat: Duration,
}

/// An error reply with a stable `kind`.
pub struct Failure(StatusCode, &'static str, String);

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let Failure(status, kind, message) = self;
        (status, Json(ErrorReply { error: ApiError { kind: kind.into(), message } }))
            .into_response()
    }
}

pub fn hello() -> Hello {
    Hello {
        name: "tempest-companion".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        api_versions: API_VERSIONS.iter().map(|v| (*v).to_owned()).collect(),
        features: FEATURES.iter().map(|f| (*f).to_owned()).collect(),
    }
}

pub fn router(companion: Arc<Companion>) -> Router {
    Router::new()
        .route("/v1/hello", get(|| async { Json(hello()) }))
        .route("/v1/worktrees", get(worktrees))
        .route("/v1/agents", get(agents))
        .route("/v1/events", get(events))
        .fallback(|| async {
            Failure(StatusCode::NOT_FOUND, "not_found", "No such endpoint".into())
        })
        .with_state(companion)
}

/// Serve on `address`, which must be a loopback address until pairing
/// exists.
pub async fn serve(companion: Arc<Companion>, address: SocketAddr) -> std::io::Result<()> {
    let listener = bind(address).await?;
    axum::serve(listener, router(companion)).await
}

pub async fn bind(address: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    if !address.ip().is_loopback() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "the companion listens only on the loopback address until phones can be paired",
        ));
    }
    tokio::net::TcpListener::bind(address).await
}

fn authorize(companion: &Companion, headers: &HeaderMap) -> Result<(), Failure> {
    let given = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim);
    match given {
        Some(token) if constant_time_eq(token.as_bytes(), companion.token.as_bytes()) => Ok(()),
        _ => Err(Failure(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "Send the development token as `Authorization: Bearer <token>`".into(),
        )),
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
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

async fn worktrees(
    State(companion): State<Arc<Companion>>,
    headers: HeaderMap,
) -> Result<Json<WorktreeList>, Failure> {
    authorize(&companion, &headers)?;
    require_core(&companion)?;
    Ok(Json(WorktreeList { worktrees: companion.hub.worktrees() }))
}

async fn agents(
    State(companion): State<Arc<Companion>>,
    headers: HeaderMap,
) -> Result<Json<AgentList>, Failure> {
    authorize(&companion, &headers)?;
    require_core(&companion)?;
    Ok(Json(AgentList { agents: companion.hub.agents() }))
}

/// `?epoch=…&since=…`: resume after the last event a phone saw.
#[derive(Deserialize, Serialize, Default)]
pub struct Resume {
    pub epoch: Option<String>,
    pub since: Option<u64>,
}

async fn events(
    State(companion): State<Arc<Companion>>,
    headers: HeaderMap,
    resume: Result<Query<Resume>, QueryRejection>,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Result<Response, Failure> {
    authorize(&companion, &headers)?;
    let bad = |message: String| Failure(StatusCode::BAD_REQUEST, "bad_request", message);
    let Query(resume) = resume.map_err(|rejection| bad(rejection.body_text()))?;
    let upgrade = upgrade.map_err(|_| bad("/v1/events is a WebSocket".into()))?;
    Ok(upgrade.on_upgrade(move |socket| stream_events(companion, resume, socket)))
}

async fn send(socket: &mut WebSocket, event: &Event) -> bool {
    let Ok(text) = serde_json::to_string(event) else {
        return false;
    };
    socket.send(Message::Text(text.into())).await.is_ok()
}

async fn stream_events(companion: Arc<Companion>, resume: Resume, mut socket: WebSocket) {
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
    loop {
        tokio::select! {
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
