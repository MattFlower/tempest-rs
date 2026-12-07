//! Runs the real helper inside a terminal of a scratch herdr-core, the way
//! an agent would. Skipped when `hc` is not installed.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde_json::json;
use tempest_hc::{HcClient, HcTerminal, RunParams, ScratchCore, find_hc};

const HOOK: &str = env!("CARGO_BIN_EXE_tempest-hook");

struct Scratch {
    client: HcClient,
    hc: std::path::PathBuf,
    _core: ScratchCore,
    _state: tempfile::TempDir,
}

impl Scratch {
    fn start() -> Option<Scratch> {
        let hc = find_hc(&std::env::var("PATH").unwrap_or_default())?;
        let state = tempfile::Builder::new().prefix("hc").tempdir_in("/tmp").unwrap();
        let session = format!("th-{}", std::process::id());
        let core = ScratchCore::start(&hc, &session, state.path()).unwrap();
        Some(Scratch { client: core.connect().unwrap(), hc, _core: core, _state: state })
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
    let _far_core =
        ScratchCore::watch_far(&scratch.hc, &far_session, far_state.path(), &scratch._core);
    let link = far_state.path().join("link.sh");
    std::fs::write(
        &link,
        format!(
            "unset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\nXDG_STATE_HOME={} HC_SOCKET={} exec sh -c \"$1\"\n",
            far_state.path().display(),
            tempest_hc::scratch_socket(far_state.path(), &far_session).display(),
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
}

#[test]
fn antigravity_stays_working_while_subprocesses_and_subagents_run() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let client = &scratch.client;
    let main_session = json!({
        "conversationId": "main-conv-1",
        "transcriptPath": "/tmp/main-1.jsonl",
        "hookEventName": "SessionStart"
    });
    let main_prompt = json!({
        "conversationId": "main-conv-1",
        "transcriptPath": "/tmp/main-1.jsonl",
        "hookEventName": "PreInvocation"
    });
    let main_stop_busy_explicit = json!({
        "conversationId": "main-conv-1",
        "transcriptPath": "/tmp/main-1.jsonl",
        "hookEventName": "Stop",
        "terminationReason": "NO_TOOL_CALL",
        "fullyIdle": false
    });
    let main_stop_busy_omitted = json!({
        "conversationId": "main-conv-1",
        "transcriptPath": "/tmp/main-1.jsonl",
        "hookEventName": "Stop",
        "terminationReason": "NO_TOOL_CALL"
    });
    let sub_start = json!({
        "conversationId": "sub-conv-1",
        "transcriptPath": "/tmp/sub-1.jsonl",
        "hookEventName": "SessionStart"
    });
    let sub_stop = json!({
        "conversationId": "sub-conv-1",
        "transcriptPath": "/tmp/sub-1.jsonl",
        "hookEventName": "Stop",
        "terminationReason": "NO_TOOL_CALL",
        "fullyIdle": true
    });
    let sub_stop_empty_alias = json!({
        "session_id": "",
        "conversationId": "sub-conv-1",
        "transcriptPath": "/tmp/sub-1.jsonl",
        "hookEventName": "Stop",
        "terminationReason": "NO_TOOL_CALL",
        "fullyIdle": true
    });
    let main_stop_done = json!({
        "conversationId": "main-conv-1",
        "transcriptPath": "/tmp/main-1.jsonl",
        "hookEventName": "Stop",
        "terminationReason": "NO_TOOL_CALL",
        "fullyIdle": true
    });
    let new_main_start = json!({
        "conversationId": "main-conv-2",
        "transcriptPath": "/tmp/main-2.jsonl",
        "hookEventName": "SessionStart"
    });

    let hook = |event: &str, payload: &serde_json::Value| {
        format!("printf '%s' '{payload}' | {HOOK} {event} antigravity > /dev/null")
    };
    let failed_lookup_sub_stop = format!(
        "printf '%s' '{sub_stop}' | HC_TERMINAL_SOCKET=/tmp/no-such-hc.sock {HOOK} stop antigravity > /dev/null"
    );
    let script = format!(
        "read a; {}; read a; {}; read a; {}; read a; {}; read a; {}; read a; {}; read a; {}; read a; {}; read a; {}; read a; {}; read a; {}; sleep 30",
        hook("session_start", &main_session),
        hook("user_prompt", &main_prompt),
        hook("stop", &main_stop_busy_explicit),
        hook("stop", &main_stop_busy_omitted),
        hook("session_start", &sub_start),
        hook("stop", &sub_stop),
        hook("stop", &sub_stop_empty_alias),
        failed_lookup_sub_stop,
        hook("user_prompt", &main_prompt),
        hook("stop", &main_stop_done),
        hook("session_start", &new_main_start),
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
    let state = |t: &HcTerminal| t.status.as_ref().map(|s| s.state.clone());
    let msg = |t: &HcTerminal| t.status.as_ref().map(|s| s.msg.clone());

    // 1. Main session starts -> idle, session label recorded.
    press();
    let started = wait_until(client, address, "idle + main session", |t| {
        state(t).as_deref() == Some("idle")
            && t.labels.get("tempest.session").map(String::as_str) == Some("main-conv-1")
    });
    assert_eq!(started.turn, 0);

    // 2. Main session begins working.
    press();
    wait_until(client, address, "working", |t| {
        state(t).as_deref() == Some("working") && msg(t).as_deref() == Some("user_prompt")
    });

    // 3. Main session yields while background subprocesses run (explicit fullyIdle: false).
    press();
    let bg_explicit = wait_until(client, address, "background_tasks status", |t| {
        state(t).as_deref() == Some("working") && msg(t).as_deref() == Some("background_tasks")
    });
    assert_eq!(bg_explicit.turn, 0, "yielding for background tasks must not finish a turn");

    // 4. Main session yields with protojson-omitted fullyIdle.
    press();
    // 5. Subagent starts while main session is working -> must be ignored.
    press();
    // 6. Subagent finishes with fullyIdle: true while main session is still working -> must be ignored.
    press();
    // 7. Subagent finishes with empty `session_id` alias alongside `conversationId` -> must be ignored.
    press();
    // 8. Subagent finishes when `terminal.get` fails/times out -> must fail closed and not write `done` to /dev/tty.
    press();
    // 9. Main session wakes back up -> msg returns to user_prompt, proving steps 4-8 ran.
    press();
    let resumed = wait_until(client, address, "main resumed after subagent", |t| {
        state(t).as_deref() == Some("working") && msg(t).as_deref() == Some("user_prompt")
    });
    assert_eq!(resumed.turn, 0, "subagent start/stop must not leave working or increment turn");
    assert_eq!(
        resumed.labels.get("tempest.session").map(String::as_str),
        Some("main-conv-1"),
        "subagent hooks must not overwrite the main session id"
    );
    assert_eq!(
        resumed.labels.get("tempest.transcript").map(String::as_str),
        Some("/tmp/main-1.jsonl"),
    );

    // 8. Main session finishes with fullyIdle: true -> now done and turn == 1.
    press();
    let done = wait_until(client, address, "done", |t| state(t).as_deref() == Some("done"));
    assert_eq!(done.turn, 1);
    assert_eq!(done.labels.get("tempest.session").map(String::as_str), Some("main-conv-1"));

    // 9. After the turn is done, `/new` starts a fresh main conversation -> accepted.
    press();
    let switched = wait_until(client, address, "new main session", |t| {
        state(t).as_deref() == Some("idle")
            && t.labels.get("tempest.session").map(String::as_str) == Some("main-conv-2")
    });
    assert_eq!(
        switched.labels.get("tempest.transcript").map(String::as_str),
        Some("/tmp/main-2.jsonl")
    );
}

/// Runs the real `tempest-hook` binary against an in-process fake herdr-core
/// Unix socket (with no controlling `/dev/tty`, exercising the label fallback
/// path and `terminal.get` RPC without requiring `hc` to be installed).
#[test]
fn antigravity_label_fallback_keeps_working_while_subprocesses_run() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Mutex};

    unsafe extern "C" {
        fn setsid() -> std::ffi::c_int;
    }

    let dir = tempfile::Builder::new().prefix("th-sock").tempdir_in("/tmp").unwrap();
    let socket_path = dir.path().join("hc.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();
    listener.set_nonblocking(true).unwrap();

    let labels = Arc::new(Mutex::new(BTreeMap::<String, String>::new()));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let server_labels = Arc::clone(&labels);
    let server_stop = Arc::clone(&stop);

    let server = std::thread::spawn(move || {
        while !server_stop.load(std::sync::atomic::Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut line = String::new();
                    if BufReader::new(&stream).read_line(&mut line).is_ok()
                        && let Ok(req) = serde_json::from_str::<serde_json::Value>(&line)
                    {
                        let id = req["id"].clone();
                        let reply = match req["method"].as_str() {
                            Some("terminal.get") => {
                                let current = server_labels.lock().unwrap().clone();
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "address": "t1",
                                        "state": "live",
                                        "labels": current
                                    }
                                })
                            }
                            Some("terminal.label") => {
                                if let Some(map) = req["params"]["labels"].as_object() {
                                    let mut guard = server_labels.lock().unwrap();
                                    for (k, v) in map {
                                        if let Some(s) = v.as_str() {
                                            guard.insert(k.clone(), s.to_owned());
                                        }
                                    }
                                }
                                json!({ "jsonrpc": "2.0", "id": id, "result": {} })
                            }
                            _ => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                        };
                        let _ = stream.write_all(format!("{reply}\n").as_bytes());
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let invoke = |event: &str, payload: serde_json::Value| {
        let mut cmd = Command::new(HOOK);
        cmd.args([event, "antigravity"])
            .env("HC_TERMINAL_SOCKET", &socket_path)
            .env("HC_TERMINAL_ID", "t1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        // Detach from any controlling tty so the hook uses the label fallback.
        // SAFETY: `setsid` is async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                let _ = setsid();
                Ok(())
            });
        }
        let mut child = cmd.spawn().unwrap();
        child.stdin.take().unwrap().write_all(payload.to_string().as_bytes()).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"{}\n");
    };

    // 1. Main session starts -> idle, session recorded.
    invoke(
        "session_start",
        json!({
            "conversationId": "main-1",
            "transcriptPath": "/tmp/main-1.jsonl",
            "hookEventName": "SessionStart"
        }),
    );
    {
        let map = labels.lock().unwrap();
        assert_eq!(map.get("tempest.status").map(String::as_str), Some("idle"), "labels={map:?}");
        assert_eq!(
            map.get("tempest.session").map(String::as_str),
            Some("main-1"),
            "labels={map:?}"
        );
    }

    // 2. Main session begins working.
    invoke("user_prompt", json!({ "conversationId": "main-1", "hookEventName": "PreInvocation" }));
    assert_eq!(labels.lock().unwrap().get("tempest.status").map(String::as_str), Some("working"));

    // 3. Main session stops with fullyIdle: false -> stays working.
    invoke(
        "stop",
        json!({
            "conversationId": "main-1",
            "hookEventName": "Stop",
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": false
        }),
    );
    {
        let map = labels.lock().unwrap();
        assert_eq!(map.get("tempest.status").map(String::as_str), Some("working"));
        assert_eq!(map.get("tempest.status-event").map(String::as_str), Some("background_tasks"));
    }

    // 4. Main session stops with protojson-omitted fullyIdle -> stays working.
    invoke(
        "stop",
        json!({
            "conversationId": "main-1",
            "hookEventName": "Stop",
            "terminationReason": "NO_TOOL_CALL"
        }),
    );
    assert_eq!(labels.lock().unwrap().get("tempest.status").map(String::as_str), Some("working"));

    // 5. Subagent starts and stops (even with fullyIdle: true) -> completely ignored.
    invoke(
        "session_start",
        json!({
            "conversationId": "sub-1",
            "transcriptPath": "/tmp/sub-1.jsonl",
            "hookEventName": "SessionStart"
        }),
    );
    invoke(
        "stop",
        json!({
            "conversationId": "sub-1",
            "transcriptPath": "/tmp/sub-1.jsonl",
            "hookEventName": "Stop",
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": true
        }),
    );
    {
        let map = labels.lock().unwrap();
        assert_eq!(map.get("tempest.status").map(String::as_str), Some("working"));
        assert_eq!(map.get("tempest.session").map(String::as_str), Some("main-1"));
        assert_eq!(map.get("tempest.transcript").map(String::as_str), Some("/tmp/main-1.jsonl"));
    }

    // 6. Main session finishes with fullyIdle: true -> now done.
    invoke(
        "stop",
        json!({
            "conversationId": "main-1",
            "hookEventName": "Stop",
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": true
        }),
    );
    {
        let map = labels.lock().unwrap();
        assert_eq!(map.get("tempest.status").map(String::as_str), Some("done"));
        assert_eq!(map.get("tempest.status-event").map(String::as_str), Some("stop"));
    }

    // 7. After done, `/new` switches to a fresh conversation -> accepted.
    invoke(
        "session_start",
        json!({
            "conversationId": "main-2",
            "transcriptPath": "/tmp/main-2.jsonl",
            "hookEventName": "SessionStart"
        }),
    );
    {
        let map = labels.lock().unwrap();
        assert_eq!(map.get("tempest.status").map(String::as_str), Some("idle"));
        assert_eq!(map.get("tempest.session").map(String::as_str), Some("main-2"));
        assert_eq!(map.get("tempest.transcript").map(String::as_str), Some("/tmp/main-2.jsonl"));
    }

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    server.join().unwrap();
}
