//! The daemon against a scratch herdr-core, with a stand-in agent that
//! reports its status as an agent's hooks would. Skipped when `hc` is not
//! installed.
//!
//! `RECORD_FIXTURES=1` also writes what it heard, with paths, ids and
//! times replaced by fixed ones, to `schema/fixtures/`.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tempest_companion::api::{AgentStatus, Event};
use tempest_companion::hub::{self, CoreAddress, Hub};
use tempest_companion::server::{self, Companion};
use tempest_control::service::{Caller, Control};
use tempest_control::types::{AgentKind, LaunchAgentParams, SendMessageParams};
use tempest_core::config::Paths;
use tempest_hc::{HcClient, find_hc, labels};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::Message;

const TOKEN: &str = "test-token";

/// Reads lines as prompts. A line containing "ask" stops at a permission
/// prompt until the next line answers it.
const FAKE_AGENT: &str = r#"#!/bin/sh
status() { printf '\033]7501;state=%s:app=claude\033\\' "$1"; }
status idle
while IFS= read -r line; do
  status working
  sleep 0.3
  case "$line" in
    *ask*)
      status blocked:kind=permission
      IFS= read -r answer
      echo "answered: $answer"
      status working
      sleep 0.3
      ;;
  esac
  echo "got: $line"
  status idle
done
"#;

struct Scratch {
    socket: PathBuf,
    client: HcClient,
    dir: tempfile::TempDir,
}

impl Scratch {
    fn start() -> Option<Scratch> {
        let hc = find_hc(&std::env::var("PATH").unwrap_or_default())?;
        let dir = tempfile::Builder::new().prefix("tq").tempdir_in("/tmp").unwrap();
        let session = format!("tq-{}", std::process::id());
        let socket = dir.path().join("herdr-core").join(&session).join(format!("{session}.sock"));
        let started = std::process::Command::new(&hc)
            .args(["server", "start"])
            .env("HC_SESSION", &session)
            .env("XDG_STATE_HOME", dir.path())
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("HC_SOCKET")
            .output()
            .unwrap();
        assert!(started.status.success(), "{}", String::from_utf8_lossy(&started.stderr));
        let deadline = Instant::now() + Duration::from_secs(10);
        let client = loop {
            match HcClient::connect_socket(&socket) {
                Ok(client) => break client,
                Err(error) => assert!(Instant::now() < deadline, "{error}"),
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let agent = dir.path().join("fake-agent");
        std::fs::write(&agent, FAKE_AGENT).unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = serde_json::json!({ "claudePath": agent, "claudeArgs": [] });
        std::fs::write(data.join("config.json"), config.to_string()).unwrap();
        let repo = dir.path().join("app");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let done =
                std::process::Command::new("git").args(args).current_dir(&repo).output().unwrap();
            assert!(done.status.success(), "git {args:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "first",
        ]);
        let scratch = Scratch { socket, client, dir };
        scratch.control().manager().add_repo(&scratch.repo()).unwrap();
        Some(scratch)
    }

    fn repo(&self) -> String {
        self.dir.path().join("app").canonicalize().unwrap().to_string_lossy().into_owned()
    }

    fn paths(&self) -> Paths {
        Paths::new(self.dir.path().join("data"))
    }

    fn control(&self) -> Control {
        let caller = Caller { cwd: self.repo(), ..Default::default() };
        let client = HcClient::connect_socket(&self.socket).unwrap();
        Control::new(client, self.paths(), caller)
    }

    fn address_of(&self, agent: &str) -> String {
        let wanted = BTreeMap::from([(labels::TERMINAL.to_owned(), agent.to_owned())]);
        self.client.list_all(&wanted).unwrap().remove(0).address
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = self.client.stop_server();
    }
}

/// A GET over plain HTTP/1.1: the status and the JSON body.
async fn get(port: u16, path: &str, token: Option<&str>) -> (u16, Value) {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let auth = token.map(|token| format!("Authorization: Bearer {token}\r\n")).unwrap_or_default();
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n{auth}Connection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).await.unwrap();
    let reply = String::from_utf8(reply).unwrap();
    let status = reply[9..12].parse().unwrap();
    let body = reply.split_once("\r\n\r\n").map(|(_, body)| body).unwrap_or_default();
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn events(port: u16, query: &str, token: &str) -> Result<Socket, String> {
    let mut request =
        format!("ws://127.0.0.1:{port}/v1/events{query}").into_client_request().unwrap();
    request.headers_mut().insert("Authorization", format!("Bearer {token}").parse().unwrap());
    tokio_tungstenite::connect_async(request)
        .await
        .map(|(socket, _)| socket)
        .map_err(|error| error.to_string())
}

/// Read events until one passes `wanted`, keeping every one heard.
async fn until(
    socket: &mut Socket,
    heard: &mut Vec<Value>,
    what: &str,
    wanted: impl Fn(&Event) -> bool,
) -> Event {
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let message = tokio::time::timeout(left, socket.next())
            .await
            .unwrap_or_else(|_| panic!("no {what} in time; heard {heard:#?}"))
            .expect("the stream stays open")
            .unwrap();
        let Message::Text(text) = message else {
            continue;
        };
        let value: Value = serde_json::from_str(&text).unwrap();
        heard.push(value.clone());
        let event: Event = serde_json::from_value(value).unwrap();
        if wanted(&event) {
            return event;
        }
    }
}

fn agent_status(event: &Event, id: &str, status: AgentStatus) -> bool {
    matches!(event, Event::Agent { agent, .. } if agent.id == id && agent.status == status)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn phones_see_agents_change_status_live() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let hub = Hub::new();
    hub::follow_core(hub.clone(), CoreAddress { socket: scratch.socket.clone() });
    hub::follow_worktrees(hub.clone(), scratch.paths(), Duration::from_millis(300));
    let companion = Arc::new(Companion {
        hub: hub.clone(),
        token: TOKEN.into(),
        heartbeat: Duration::from_millis(400),
    });
    let listener = server::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, server::router(companion)).await });
    assert!(server::bind("0.0.0.0:0".parse().unwrap()).await.is_err(), "loopback only");

    let mut fixtures: BTreeMap<&str, Value> = BTreeMap::new();

    // Hello needs no token; everything else does.
    let (status, hello) = get(port, "/v1/hello", None).await;
    assert_eq!(status, 200);
    assert_eq!(hello["apiVersions"], serde_json::json!(["v1"]));
    assert!(hello["features"].as_array().unwrap().iter().any(|f| f == "events"));
    fixtures.insert("hello", hello);
    let (status, refused) = get(port, "/v1/agents", None).await;
    assert_eq!((status, refused["error"]["kind"].as_str()), (401, Some("unauthorized")));
    fixtures.insert("error-unauthorized", refused);
    let (status, _) = get(port, "/v1/agents", Some("wrong")).await;
    assert_eq!(status, 401);
    assert!(events(port, "", "wrong").await.is_err(), "the stream wants the token too");
    let (status, missing) = get(port, "/v1/nothing", Some(TOKEN)).await;
    assert_eq!((status, missing["error"]["kind"].as_str()), (404, Some("not_found")));
    fixtures.insert("error-not-found", missing);
    let (status, not_a_socket) = get(port, "/v1/events", Some(TOKEN)).await;
    assert_eq!((status, not_a_socket["error"]["kind"].as_str()), (400, Some("bad_request")));
    fixtures.insert("error-bad-request", not_a_socket);

    // Wait for the hub to reach the core and find the repository.
    let deadline = Instant::now() + Duration::from_secs(20);
    while !(hub.is_connected() && !hub.worktrees().is_empty()) {
        assert!(Instant::now() < deadline, "the hub never caught up");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let mut socket = events(port, "", TOKEN).await.unwrap();
    let mut heard = Vec::new();
    let first = until(&mut socket, &mut heard, "snapshot", |_| true).await;
    let Event::Snapshot { epoch, agents, worktrees, .. } = first else {
        panic!("the stream starts with a snapshot, not {first:?}");
    };
    assert!(agents.is_empty());
    assert_eq!(worktrees.len(), 1);
    assert_eq!(worktrees[0].path, scratch.repo());

    // Launch the stand-in as Claude, the way `tempest agent launch` does.
    let launched = tokio::task::spawn_blocking({
        let mut control = scratch.control();
        move || {
            control
                .launch(LaunchAgentParams {
                    agent: Some(AgentKind::Claude),
                    label: Some("Worker".into()),
                    ..Default::default()
                })
                .unwrap()
        }
    })
    .await
    .unwrap();
    let id = launched.id.clone();
    let idle = until(&mut socket, &mut heard, "the new agent", |event| {
        agent_status(event, &id, AgentStatus::Idle)
    })
    .await;
    if let Event::Agent { agent, .. } = &idle {
        assert_eq!(agent.label, "Worker");
        assert_eq!(agent.worktree_path, scratch.repo());
        assert!(agent.worktree_id.is_some());
    }

    // A prompt that stops at a permission prompt.
    let send = |message: &str, now: bool| {
        let mut control = scratch.control();
        let params = SendMessageParams {
            target_id: id.clone(),
            message: message.into(),
            raw: now,
            now,
            ..Default::default()
        };
        tokio::task::spawn_blocking(move || control.send(params).map(|_| ()).unwrap())
    };
    send("please ask", false).await.unwrap();
    let working = until(&mut socket, &mut heard, "working", |event| {
        agent_status(event, &id, AgentStatus::Working)
    })
    .await;
    let needs = until(&mut socket, &mut heard, "needsInput", |event| {
        agent_status(event, &id, AgentStatus::NeedsInput)
    })
    .await;
    if let Event::Agent { agent, .. } = &needs {
        assert_eq!(agent.needs.as_deref(), Some("permission"));
    }
    let summary = until(&mut socket, &mut heard, "a worktree summary", |event| {
        matches!(event, Event::Worktrees { worktrees, .. }
            if worktrees[0].status == Some(AgentStatus::NeedsInput))
    })
    .await;
    let (status, listed) = get(port, "/v1/agents", Some(TOKEN)).await;
    assert_eq!(status, 200);
    assert_eq!(listed["agents"][0]["status"], "needsInput");
    fixtures.insert("agents", listed);
    let (status, worktree_list) = get(port, "/v1/worktrees", Some(TOKEN)).await;
    assert_eq!(
        (status, worktree_list["worktrees"][0]["status"].as_str()),
        (200, Some("needsInput"))
    );
    fixtures.insert("worktrees", worktree_list);

    // Answered: it works, finishes, and the turn is unseen until marked seen.
    send("y", true).await.unwrap();
    let finished = until(&mut socket, &mut heard, "finishedUnseen", |event| {
        agent_status(event, &id, AgentStatus::FinishedUnseen)
    })
    .await;
    let address = scratch.address_of(&id);
    let turn = scratch.client.get(&address).unwrap().turn;
    let seen = BTreeMap::from([(labels::SEEN.to_owned(), turn.to_string())]);
    scratch.client.label(&address, &seen).unwrap();
    let seen_idle = until(&mut socket, &mut heard, "idle once seen", |event| {
        agent_status(event, &id, AgentStatus::Idle)
    })
    .await;

    // A heartbeat carries the last change this phone was sent, and a phone
    // resuming from it is sent nothing it already has.
    let beat = until(&mut socket, &mut heard, "a heartbeat", |event| {
        matches!(event, Event::Heartbeat { .. })
    })
    .await;
    let Event::Heartbeat { seq } = beat else { unreachable!() };
    assert_eq!(seq, hub.seq());
    let mut resumed = events(port, &format!("?epoch={epoch}&since={seq}"), TOKEN).await.unwrap();
    let mut resumed_heard = Vec::new();
    let next = until(&mut resumed, &mut resumed_heard, "anything", |_| true).await;
    assert!(matches!(next, Event::Heartbeat { seq: same } if same == seq), "{next:?}");
    // From an earlier change, the ones after it, with no snapshot.
    let mut replayed =
        events(port, &format!("?epoch={epoch}&since={}", seq - 1), TOKEN).await.unwrap();
    let next = until(&mut replayed, &mut Vec::new(), "the replay", |_| true).await;
    assert_eq!(next.seq(), seq);
    assert!(!matches!(next, Event::Snapshot { .. }));
    // Another epoch cannot be resumed: a fresh snapshot instead.
    let mut stranger = events(port, &format!("?epoch=old&since={seq}"), TOKEN).await.unwrap();
    let next = until(&mut stranger, &mut Vec::new(), "a snapshot", |_| true).await;
    let snapshot = match &next {
        Event::Snapshot { agents, .. } => {
            assert_eq!(agents.len(), 1);
            serde_json::to_value(&next).unwrap()
        }
        other => panic!("expected a snapshot, got {other:?}"),
    };
    let _ = resumed.close(None).await;
    let _ = replayed.close(None).await;
    let _ = stranger.close(None).await;

    // It ends, then its terminal is removed.
    scratch.client.kill(&address).unwrap();
    let exited = until(&mut socket, &mut heard, "exited", |event| {
        agent_status(event, &id, AgentStatus::Exited)
    })
    .await;
    let _ = scratch.client.remove(&address);
    let removed = until(
        &mut socket,
        &mut heard,
        "agentRemoved",
        |event| matches!(event, Event::AgentRemoved { id: gone, .. } if *gone == id),
    )
    .await;
    let _ = socket.send(Message::Close(None)).await;

    // Every message was in order, with no gaps.
    let seqs: Vec<u64> = heard
        .iter()
        .filter(|event| event["type"] != "heartbeat")
        .map(|event| event["seq"].as_u64().unwrap())
        .collect();
    assert!(seqs.windows(2).all(|pair| pair[1] == pair[0] + 1), "{seqs:?}");

    if std::env::var_os("RECORD_FIXTURES").is_some() {
        let value = |event: &Event| serde_json::to_value(event).unwrap();
        fixtures.insert("event-snapshot", snapshot);
        fixtures.insert("event-agent-idle", value(&seen_idle));
        fixtures.insert("event-agent-working", value(&working));
        fixtures.insert("event-agent-needs-input", value(&needs));
        fixtures.insert("event-agent-finished-unseen", value(&finished));
        fixtures.insert("event-agent-exited", value(&exited));
        fixtures.insert("event-agent-removed", value(&removed));
        fixtures.insert("event-worktrees", value(&summary));
        fixtures.insert("event-heartbeat", value(&beat));
        record(&scratch, &epoch, &id, &fixtures);
    }
}

/// Write the fixtures with what changes from run to run made fixed.
fn record(scratch: &Scratch, epoch: &str, agent: &str, fixtures: &BTreeMap<&str, Value>) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("schema").join("fixtures");
    std::fs::create_dir_all(&dir).unwrap();
    let worktrees = tempest_companion::hub::known_worktrees(&scratch.paths());
    let mut swaps = vec![
        (scratch.repo(), "/Users/demo/code/app".to_owned()),
        (epoch.to_owned(), "5e1f0c9a3b7d".to_owned()),
        (agent.to_owned(), "0b6f1d2e-8c4a-4f3b-9e7d-5a2c1b0e9f84".to_owned()),
    ];
    // A repository's own worktree shares its id, so repositories go first.
    for worktree in &worktrees {
        swaps.push((worktree.repo_id.clone(), "repo-1".to_owned()));
    }
    for (index, worktree) in worktrees.iter().enumerate() {
        swaps.push((worktree.id.clone(), format!("worktree-{}", index + 1)));
    }
    for (name, fixture) in fixtures {
        let mut text = serde_json::to_string_pretty(fixture).unwrap();
        for (from, to) in &swaps {
            text = text.replace(from.as_str(), to);
        }
        let mut value: Value = serde_json::from_str(&text).unwrap();
        fix_times(&mut value);
        let mut text = serde_json::to_string_pretty(&value).unwrap();
        text.push('\n');
        std::fs::write(dir.join(format!("{name}.json")), text).unwrap();
    }
}

fn fix_times(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, field) in map.iter_mut() {
                if (key == "statusSince" || key == "createdAt") && field.is_u64() {
                    *field = Value::from(1_796_000_000_000u64);
                } else {
                    fix_times(field);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(fix_times),
        _ => {}
    }
}
