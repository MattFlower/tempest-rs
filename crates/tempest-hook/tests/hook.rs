//! Runs the real helper inside a terminal of a scratch herdr-core, the way
//! an agent would. Skipped when `hc` is not installed.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde_json::json;
use tempest_hc::{HcClient, HcTerminal, RunParams, find_hc};

const HOOK: &str = env!("CARGO_BIN_EXE_tempest-hook");

struct Scratch {
    client: HcClient,
    _state: tempfile::TempDir,
}

impl Scratch {
    fn start() -> Option<Scratch> {
        let hc = find_hc(&std::env::var("PATH").unwrap_or_default())?;
        let state = tempfile::Builder::new().prefix("hc").tempdir_in("/tmp").unwrap();
        let session = format!("th-{}", std::process::id());
        let socket = state.path().join("herdr-core").join(&session).join(format!("{session}.sock"));
        let started = std::process::Command::new(&hc)
            .args(["server", "start"])
            .env("HC_SESSION", &session)
            .env("XDG_STATE_HOME", state.path())
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("HC_SOCKET")
            .output()
            .unwrap();
        assert!(started.status.success());
        let deadline = Instant::now() + Duration::from_secs(10);
        let client = loop {
            match HcClient::connect_socket(&socket) {
                Ok(client) => break client,
                Err(error) => assert!(Instant::now() < deadline, "{error}"),
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        Some(Scratch { client, _state: state })
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = self.client.stop_server();
    }
}

fn wait_until(
    client: &HcClient,
    address: &str,
    what: &str,
    done: impl Fn(&HcTerminal) -> bool,
) -> HcTerminal {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let terminal = client.get(address).unwrap();
        if done(&terminal) {
            return terminal;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}: {terminal:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn hooks_report_status_and_session_details_to_the_core() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let client = &scratch.client;
    let payload =
        json!({ "session_id": "sess-123", "transcript_path": "/tmp/t.jsonl", "cwd": "/tmp" });
    // Each `read` waits for a key, so the test controls when each hook fires.
    let hook = |event: &str| format!("echo '{payload}' | {HOOK} {event} claude");
    let script = format!(
        "read a; {}; read a; {}; read a; {}; read a; {}; sleep 30",
        hook("user_prompt"),
        hook("permission_request"),
        hook("pre_tool_use"),
        hook("stop"),
    );
    let terminal = client
        .run(RunParams {
            argv: vec!["/bin/sh".into(), "-c".into(), script],
            cwd: Some("/tmp".into()),
            labels: BTreeMap::new(),
            ..Default::default()
        })
        .unwrap();
    let address = terminal.address.as_str();
    let press =
        || client.call("terminal.keys", json!({ "terminal": address, "keys": ["enter"] })).unwrap();
    let state = |terminal: &HcTerminal| terminal.status.as_ref().map(|status| status.state.clone());

    press();
    let working =
        wait_until(client, address, "working", |t| state(t).as_deref() == Some("working"));
    let status = working.status.unwrap();
    assert_eq!(status.app, "claude");
    // The event type rides along, base64 in transit and decoded by the core.
    assert_eq!(status.msg, "user_prompt");
    let labelled = wait_until(client, address, "the session label", |t| {
        t.labels.contains_key("tempest.session")
    });
    assert_eq!(labelled.labels["tempest.session"], "sess-123");
    assert_eq!(labelled.labels["tempest.transcript"], "/tmp/t.jsonl");

    press();
    let blocked =
        wait_until(client, address, "blocked", |t| state(t).as_deref() == Some("blocked"));
    assert_eq!(blocked.status.unwrap().kind.as_deref(), Some("permission"));
    assert_eq!(blocked.turn, 1, "leaving working ended a turn");

    press();
    wait_until(client, address, "working again", |t| state(t).as_deref() == Some("working"));

    press();
    let done = wait_until(client, address, "done", |t| state(t).as_deref() == Some("done"));
    assert_eq!(done.turn, 2);
}

#[test]
fn it_never_fails_or_blocks_the_agent() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    // No terminal, no core, no arguments, nonsense on stdin: still exit 0, quickly.
    for args in [vec![], vec!["stop"], vec!["user_prompt", "codex"], vec!["unknown_event"]] {
        let started = Instant::now();
        let mut child = Command::new(HOOK)
            .args(&args)
            .env_remove("HC_TERMINAL_SOCKET")
            .env_remove("HC_TERMINAL_ID")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"{ not json").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(started.elapsed() < Duration::from_secs(2), "{args:?}");
    }

    // `--version` prints the package version and exits cleanly without reading stdin.
    let output = Command::new(HOOK).arg("--version").stdin(Stdio::null()).output().unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        format!("tempest-hook {}", env!("CARGO_PKG_VERSION"))
    );

    // Antigravity requires a JSON object on stdout from every hook.
    let output =
        Command::new(HOOK).args(["stop", "antigravity"]).stdin(Stdio::null()).output().unwrap();
    assert_eq!(output.stdout, b"{}\n");
    assert!(output.status.success());

    // A core that is not there costs a failed connect, not a hang.
    let started = Instant::now();
    let output = Command::new(HOOK)
        .args(["stop"])
        .env("HC_TERMINAL_SOCKET", "/tmp/definitely-not-a-socket")
        .env("HC_TERMINAL_ID", "t1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn hooks_on_a_remote_machine_forward_status_turns_and_session_labels() {
    use std::sync::mpsc;
    use tempest_hc::HcNotice;

    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let client = &scratch.client;

    // Stand up a second "far" herdr-core reached through a script, as SSH hosts are.
    let far_state = tempfile::Builder::new().prefix("thf").tempdir_in("/tmp").unwrap();
    let far_session = format!("th-far-{}", std::process::id());
    let link = far_state.path().join("link.sh");
    std::fs::write(
        &link,
        format!(
            "unset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\nXDG_STATE_HOME={} exec sh -c \"$1\"\n",
            far_state.path().display()
        ),
    )
    .unwrap();
    let via = format!("sh {}", link.display());
    client.add_machine_via(&via, "box", Some(&far_session)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !client.machines().unwrap().iter().any(|m| m.name == "box" && m.is_connected()) {
        assert!(Instant::now() < deadline, "far machine never connected");
        std::thread::sleep(Duration::from_millis(50));
    }

    let (events_tx, events_rx) = mpsc::channel();
    let ours = BTreeMap::from([("tempest".to_owned(), "1".to_owned())]);
    client.subscribe(&ours, move |notice| drop(events_tx.send(notice))).unwrap();

    let payload = json!({
        "session_id": "remote-sess-42",
        "transcript_path": "/tmp/remote-t.jsonl",
        "cwd": "/tmp"
    });
    let hook = |event: &str| format!("echo '{payload}' | {HOOK} {event} claude");
    let script = format!(
        "read a; {}; read a; {}; read a; {}; sleep 30",
        hook("user_prompt"),
        hook("permission_request"),
        hook("stop"),
    );
    let terminal = client
        .run(RunParams {
            argv: vec!["/bin/sh".into(), "-c".into(), script],
            cwd: Some("/tmp".into()),
            labels: ours,
            on: Some("box".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(terminal.address.starts_with("box/"), "{}", terminal.address);
    let address = terminal.address.clone();
    let press = || {
        client.call("terminal.keys", json!({ "terminal": address, "keys": ["enter"] })).unwrap();
    };

    // The hook's status travels in the terminal's output and its labels by
    // a direct call, so the core can announce them in either order. Events
    // that are not the one being waited for are kept for the next wait.
    let backlog = std::cell::RefCell::new(Vec::<tempest_hc::HcEvent>::new());
    let wait_event = |pred: &dyn Fn(&tempest_hc::HcEvent) -> bool, what: &str| {
        let kept = backlog.borrow().iter().position(pred);
        if let Some(at) = kept {
            return backlog.borrow_mut().remove(at);
        }
        // Generous: the far core is reached through a script, and the whole
        // workspace's tests start cores of their own at the same time.
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match events_rx
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("timed out waiting for event: {what}"))
            {
                HcNotice::Event(ev) if ev.terminal.as_deref() == Some(address.as_str()) => {
                    if pred(&ev) {
                        return ev;
                    }
                    backlog.borrow_mut().push(ev);
                }
                _ => {}
            }
        }
    };

    press();
    wait_event(
        &|ev| ev.kind == "status" && ev.data["status"]["state"] == "working",
        "remote working status",
    );
    let labelled = wait_event(
        &|ev| ev.kind == "labels" && ev.data["labels"]["tempest.session"] == "remote-sess-42",
        "remote session label",
    );
    assert_eq!(labelled.data["labels"]["tempest.transcript"], "/tmp/remote-t.jsonl");

    press();
    wait_event(
        &|ev| ev.kind == "status" && ev.data["status"]["state"] == "blocked",
        "remote blocked status",
    );

    press();
    wait_event(
        &|ev| ev.kind == "status" && ev.data["status"]["state"] == "done",
        "remote done status",
    );
    let now = wait_until(client, &address, "turn counter >= 1", |t| t.turn >= 1);
    assert_eq!(now.labels["tempest.session"], "remote-sess-42");

    // Marking seen from the local core writes the label back to the remote terminal.
    client
        .label(&address, &BTreeMap::from([("tempest.seen".to_owned(), now.turn.to_string())]))
        .unwrap();
    assert_eq!(client.get(&address).unwrap().labels["tempest.seen"], now.turn.to_string());

    // Stop the far scratch core cleanly.
    let far_socket =
        far_state.path().join("herdr-core").join(&far_session).join(format!("{far_session}.sock"));
    if let Ok(far) = HcClient::connect_socket(&far_socket) {
        let _ = far.stop_server();
    }
}
