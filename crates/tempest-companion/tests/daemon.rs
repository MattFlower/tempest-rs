//! The daemon against a scratch herdr-core, with a stand-in agent that
//! reports its status as an agent's hooks would. Skipped when `hc` is not
//! installed.
//!
//! `RECORD_FIXTURES=1` also writes what it heard, with paths, ids and
//! times replaced by fixed ones, to `schema/fixtures/`.

mod common;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tempest_companion::api::{AgentStatus, Event, Placement};
use tempest_companion::auth::Limits;
use tempest_companion::hub::{self, CoreAddress, Hub};
use tempest_control::service::{Caller, Control};
use tempest_control::types::{AgentKind, LaunchAgentParams, SendMessageParams};
use tempest_core::companion::Files;
use tempest_core::config::Paths;
use tempest_hc::{HcClient, RunParams, ScratchCore, find_hc, labels};
use tokio_tungstenite::tungstenite::protocol::Message;

use common::{Daemon, Phone, Socket};

/// Reads lines as prompts. A line containing "ask" stops at a permission
/// prompt until the next line answers it.
const FAKE_AGENT: &str = r#"#!/bin/sh
status() { printf '\033]7501;state=%s:app=claude\033\\' "$1"; }
status idle
while IFS= read -r line; do
  status working
  sleep 0.05
  case "$line" in
    *ask*)
      status blocked:kind=permission
      IFS= read -r answer
      echo "answered: $answer"
      status working
      sleep 0.05
      ;;
  esac
  echo "got: $line"
  status idle
done
"#;

struct Scratch {
    socket: PathBuf,
    client: HcClient,
    _core: ScratchCore,
    dir: tempfile::TempDir,
}

impl Scratch {
    fn start() -> Option<Scratch> {
        let hc = find_hc(&std::env::var("PATH").unwrap_or_default())?;
        let dir = tempfile::Builder::new().prefix("tq").tempdir_in("/tmp").unwrap();
        let session = format!("tq-{}", std::process::id());
        let core = ScratchCore::start(&hc, &session, dir.path()).unwrap();
        let socket = core.socket();
        let client = core.connect().unwrap();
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
        let scratch = Scratch { socket, client, _core: core, dir };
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
    hub::follow_worktrees(hub.clone(), scratch.paths(), Duration::from_millis(100));
    hub::follow_saved(hub.clone(), scratch.paths(), Duration::from_millis(250));
    let daemon = Daemon::on(
        Files::of(&scratch.paths()),
        hub.clone(),
        Limits { approval: Duration::from_secs(10), ..Limits::default() },
        Duration::from_millis(150),
    );

    let mut fixtures: BTreeMap<&str, Value> = BTreeMap::new();

    // Hello needs no session; everything else does.
    let (status, hello) = daemon.get("/v1/hello", None).await;
    assert_eq!(status, 200);
    assert_eq!(hello["apiVersions"], serde_json::json!(["v1"]));
    assert!(hello["features"].as_array().unwrap().iter().any(|f| f == "events"));
    fixtures.insert("hello", hello);
    let (status, refused) = daemon.get("/v1/agents", None).await;
    assert_eq!((status, refused["error"]["kind"].as_str()), (401, Some("unauthorized")));
    fixtures.insert("error-unauthorized", refused);
    assert!(daemon.events("", Some("wrong")).await.is_err(), "the stream wants a session too");

    // Pair a phone, as Settings → Phone and the phone app do between them.
    let phone = Phone::new("Sam's iPhone");
    let (status, closed) =
        daemon.post("/v1/pair", &phone.pair_request(&daemon.fingerprint, &"0".repeat(32))).await;
    assert_eq!((status, closed["error"]["kind"].as_str()), (403, Some("pairing_closed")));
    fixtures.insert("error-pairing-closed", closed);
    let unpaired = daemon.session(&phone).await.unwrap_err();
    assert_eq!(unpaired.1["error"]["kind"], "not_paired");
    fixtures.insert("error-not-paired", unpaired.1);
    let (_, code) = daemon.show_code();
    let addresses = ["192.168.1.20".to_owned(), "100.101.102.103".to_owned()];
    fixtures.insert(
        "pairing-code",
        tempest_core::companion::store::pairing_code(
            "Studio Mac",
            &addresses,
            7419,
            &daemon.fingerprint,
            &code,
        ),
    );
    let pair_request = phone.pair_request(&daemon.fingerprint, &code);
    let ((status, paired), _) =
        tokio::join!(daemon.post("/v1/pair", &pair_request), daemon.decide(true));
    assert_eq!(status, 200, "{paired}");
    fixtures.insert("pair-request", pair_request.clone());
    fixtures.insert("pair-reply", paired);
    let (_, challenge) = daemon.post("/v1/auth/challenge", &serde_json::json!({})).await;
    let session_request =
        phone.session_request(&daemon.fingerprint, challenge["challenge"].as_str().unwrap());
    let (status, session) = daemon.post("/v1/auth/session", &session_request).await;
    assert_eq!(status, 200, "{session}");
    let token = session["token"].as_str().unwrap().to_owned();
    let token = token.as_str();
    // What a phone signs, spelled out, for the phone app's tests to
    // check its own messages and signature format against.
    fixtures.insert(
        "vector-pair",
        serde_json::json!({
            "fingerprint": daemon.fingerprint,
            "code": code,
            "publicKey": phone.public_key,
            "phoneId": phone.id,
            "checkDigits": tempest_core::companion::store::check_digits(&phone.public_key),
            "message": tempest_core::companion::store::pair_message(
                &daemon.fingerprint, &code, &phone.public_key),
            "signature": pair_request["signature"],
        }),
    );
    fixtures.insert(
        "vector-auth",
        serde_json::json!({
            "fingerprint": daemon.fingerprint,
            "publicKey": phone.public_key,
            "phoneId": phone.id,
            "challenge": challenge["challenge"],
            "message": tempest_core::companion::store::auth_message(
                &daemon.fingerprint, &phone.id, challenge["challenge"].as_str().unwrap()),
            "signature": session_request["signature"],
        }),
    );
    fixtures.insert("auth-challenge", challenge);
    fixtures.insert("auth-session-request", session_request);
    fixtures.insert("auth-session", session);

    let (status, missing) = daemon.get("/v1/nothing", Some(token)).await;
    assert_eq!((status, missing["error"]["kind"].as_str()), (404, Some("not_found")));
    fixtures.insert("error-not-found", missing);
    let (status, not_a_socket) = daemon.get("/v1/events", Some(token)).await;
    assert_eq!((status, not_a_socket["error"]["kind"].as_str()), (400, Some("bad_request")));
    fixtures.insert("error-bad-request", not_a_socket);

    // Wait for the hub to reach the core and find the repository.
    let deadline = Instant::now() + Duration::from_secs(20);
    while !(hub.is_connected() && !hub.worktrees().is_empty()) {
        assert!(Instant::now() < deadline, "the hub never caught up");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let mut socket = daemon.events("", Some(token)).await.unwrap();
    let mut heard = Vec::new();
    let first = until(&mut socket, &mut heard, "snapshot", |_| true).await;
    let Event::Snapshot { epoch, agents, worktrees, terminals, .. } = first else {
        panic!("the stream starts with a snapshot, not {first:?}");
    };
    assert!(agents.is_empty() && terminals.is_empty());
    assert_eq!(worktrees.len(), 1);
    assert_eq!(worktrees[0].path, scratch.repo());

    // Launch the stand-in as Claude, the way `tempest agent launch` does,
    // timing how soon a phone hears of it.
    let asked = Instant::now();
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
    let launch_returned = asked.elapsed();
    let id = launched.id.clone();
    let appeared = until(
        &mut socket,
        &mut heard,
        "the new agent",
        |event| matches!(event, Event::Agent { agent, .. } if agent.id == id),
    )
    .await;
    let heard_of_launch = asked.elapsed();
    let idle = if agent_status(&appeared, &id, AgentStatus::Idle) {
        appeared
    } else {
        until(&mut socket, &mut heard, "the new agent idle", |event| {
            agent_status(event, &id, AgentStatus::Idle)
        })
        .await
    };
    let heard_idle = asked.elapsed();
    eprintln!(
        "launch: the call returned after {launch_returned:?}; the phone heard of the agent \
         after {heard_of_launch:?}, and of it at its prompt after {heard_idle:?}"
    );
    // The core has the terminal by the time the launch returns, however
    // long the launcher took: the daemon answers for what comes after.
    let after_launch = heard_of_launch.saturating_sub(launch_returned);
    assert!(after_launch < Duration::from_secs(1), "{after_launch:?} after the launch returned");
    let Event::Agent { agent, .. } = &idle else { unreachable!() };
    assert_eq!(agent.label, "Worker");
    assert_eq!(agent.worktree_path, scratch.repo());
    assert!(agent.worktree_id.is_some());
    // The app has saved no tab for it: it runs in the background.
    assert_eq!(agent.placement, Some(Placement::NoTab));
    let no_tab = idle.clone();

    // The app gives it a tab and saves its tabs, as it does within half a
    // second of opening one.
    let session_state = serde_json::json!({
        "version": 1,
        "workspaces": { scratch.repo(): { "workspacePath": scratch.repo(), "paneTree": {
            "type": "leaf",
            "pane": { "selectedTabIndex": 0, "tabs": [
                { "kind": "claude", "label": "Worker", "terminalId": id },
                { "kind": "shell", "label": "Server", "terminalId": "shell-1" },
            ] },
        } } },
    });
    let saved = Instant::now();
    std::fs::write(scratch.paths().session_state_file(), session_state.to_string()).unwrap();
    until(&mut socket, &mut heard, "the agent in a tab", |event| {
        matches!(event, Event::Agent { agent, .. }
            if agent.id == id && agent.placement == Some(Placement::InTab))
    })
    .await;
    eprintln!("tabs: the phone heard of a saved tab after {:?}", saved.elapsed());

    // A shell beside it: a terminal, not an agent.
    let shell_labels = BTreeMap::from([
        (labels::OWNER.to_owned(), "1".to_owned()),
        (labels::TERMINAL.to_owned(), "shell-1".to_owned()),
        (labels::KIND.to_owned(), "shell".to_owned()),
        (labels::WORKTREE.to_owned(), scratch.repo()),
    ]);
    let shell = scratch
        .client
        .run(RunParams {
            cwd: Some(scratch.repo()),
            labels: shell_labels,
            cols: 80,
            rows: 24,
            ..Default::default()
        })
        .unwrap();
    let shell_started = until(
        &mut socket,
        &mut heard,
        "the shell",
        |event| matches!(event, Event::Terminal { terminal, .. } if terminal.id == "shell-1"),
    )
    .await;
    if let Event::Terminal { terminal, .. } = &shell_started {
        assert_eq!((terminal.kind.as_str(), terminal.label.as_str()), ("shell", "Server"));
        assert_eq!(terminal.placement, Some(Placement::InTab));
        assert_eq!(terminal.worktree_path, scratch.repo());
    }
    let (status, terminal_list) = daemon.get("/v1/terminals", Some(token)).await;
    assert_eq!((status, terminal_list["terminals"][0]["id"].as_str()), (200, Some("shell-1")));
    fixtures.insert("terminals", terminal_list);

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
    let (status, listed) = daemon.get("/v1/agents", Some(token)).await;
    assert_eq!(status, 200);
    assert_eq!(listed["agents"][0]["status"], "needsInput");
    fixtures.insert("agents", listed);
    let (status, worktree_list) = daemon.get("/v1/worktrees", Some(token)).await;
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
    let mut resumed =
        daemon.events(&format!("?epoch={epoch}&since={seq}"), Some(token)).await.unwrap();
    let mut resumed_heard = Vec::new();
    let next = until(&mut resumed, &mut resumed_heard, "anything", |_| true).await;
    assert!(matches!(next, Event::Heartbeat { seq: same } if same == seq), "{next:?}");
    // From an earlier change, the ones after it, with no snapshot.
    let mut replayed =
        daemon.events(&format!("?epoch={epoch}&since={}", seq - 1), Some(token)).await.unwrap();
    let next = until(&mut replayed, &mut Vec::new(), "the replay", |_| true).await;
    assert_eq!(next.seq(), seq);
    assert!(!matches!(next, Event::Snapshot { .. }));
    // Another epoch cannot be resumed: a fresh snapshot instead.
    let mut stranger =
        daemon.events(&format!("?epoch=old&since={seq}"), Some(token)).await.unwrap();
    let next = until(&mut stranger, &mut Vec::new(), "a snapshot", |_| true).await;
    let snapshot = match &next {
        Event::Snapshot { agents, terminals, .. } => {
            assert_eq!((agents.len(), terminals.len()), (1, 1));
            serde_json::to_value(&next).unwrap()
        }
        other => panic!("expected a snapshot, got {other:?}"),
    };
    let _ = resumed.close(None).await;
    let _ = replayed.close(None).await;
    let _ = stranger.close(None).await;

    // It ends, then its terminal is removed.
    let killed = Instant::now();
    scratch.client.kill(&address).unwrap();
    let exited = until(&mut socket, &mut heard, "exited", |event| {
        agent_status(event, &id, AgentStatus::Exited)
    })
    .await;
    let heard_of_exit = killed.elapsed();
    eprintln!("exit: the phone heard the agent had ended after {heard_of_exit:?}");
    assert!(heard_of_exit < Duration::from_secs(1), "{heard_of_exit:?}");
    let _ = scratch.client.remove(&address);
    let removed = until(
        &mut socket,
        &mut heard,
        "agentRemoved",
        |event| matches!(event, Event::AgentRemoved { id: gone, .. } if *gone == id),
    )
    .await;

    // The shell ends and goes too.
    scratch.client.kill(&shell.address).unwrap();
    let shell_exited = until(&mut socket, &mut heard, "the shell exited", |event| {
        matches!(event, Event::Terminal { terminal, .. }
            if terminal.id == "shell-1" && terminal.status == AgentStatus::Exited)
    })
    .await;
    let _ = scratch.client.remove(&shell.address);
    let shell_removed = until(
        &mut socket,
        &mut heard,
        "terminalRemoved",
        |event| matches!(event, Event::TerminalRemoved { id: gone, .. } if gone == "shell-1"),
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
        fixtures.insert("event-agent-no-tab", value(&no_tab));
        fixtures.insert("event-terminal", value(&shell_started));
        fixtures.insert("event-terminal-exited", value(&shell_exited));
        fixtures.insert("event-terminal-removed", value(&shell_removed));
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
                if (key == "statusSince" || key == "createdAt" || key == "pairedAt")
                    && field.is_u64()
                {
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
