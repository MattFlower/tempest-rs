//! Drives a real herdr-core in a scratch session. Skipped when `hc` is not
//! installed.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempest_hc::{AttachSink, HcClient, HcError, HcNotice, RunParams, find_hc};

/// A core of its own, with its state in a scratch directory, stopped at the end.
struct Scratch {
    client: HcClient,
    hc: PathBuf,
    session: String,
    _state: tempfile::TempDir,
}

impl Scratch {
    fn start(name: &str) -> Option<Scratch> {
        let Some(hc) = find_hc(&std::env::var("PATH").unwrap_or_default()) else {
            eprintln!("skipped: hc is not installed");
            return None;
        };
        // Short, so the socket path fits; scratch, so no real state is touched.
        let state = tempfile::Builder::new().prefix("hc").tempdir_in("/tmp").unwrap();
        let session = format!("t3-{name}-{}", std::process::id());
        let socket = state.path().join("herdr-core").join(&session).join(format!("{session}.sock"));
        let started = std::process::Command::new(&hc)
            .args(["server", "start"])
            .env("HC_SESSION", &session)
            .env("XDG_STATE_HOME", state.path())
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
        Some(Scratch { client, hc, session, _state: state })
    }

    /// Run `hc` against this core, as a process inside one of its terminals would.
    fn reconnect(&self) -> HcClient {
        let socket = self
            ._state
            .path()
            .join("herdr-core")
            .join(&self.session)
            .join(format!("{}.sock", self.session));
        HcClient::connect_socket(&socket).unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = self.client.stop_server();
        let _ = &self.hc;
    }
}

/// Collects a stream so a test can wait for text to appear in it.
struct Collector {
    data: Sender<Vec<u8>>,
    closed: Sender<Value>,
}

impl AttachSink for Collector {
    fn data(&mut self, bytes: &[u8]) {
        let _ = self.data.send(bytes.to_vec());
    }
    fn closed(&mut self, reason: Value) {
        let _ = self.closed.send(reason);
    }
}

fn collector() -> (Box<Collector>, Receiver<Vec<u8>>, Receiver<Value>) {
    let (data, data_out) = mpsc::channel();
    let (closed, closed_out) = mpsc::channel();
    (Box::new(Collector { data, closed }), data_out, closed_out)
}

fn read_until(stream: &Receiver<Vec<u8>>, needle: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut text = String::new();
    while !text.contains(needle) {
        let left = deadline.saturating_duration_since(Instant::now());
        let chunk = stream
            .recv_timeout(left)
            .unwrap_or_else(|_| panic!("never saw {needle:?} in {text:?}"));
        text.push_str(&String::from_utf8_lossy(&chunk));
    }
    text
}

fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs.iter().map(|(key, value)| (key.to_string(), value.to_string())).collect()
}

fn shell(script: &str, with: &[(&str, &str)]) -> RunParams {
    RunParams {
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        cwd: Some("/tmp".into()),
        env: BTreeMap::from([("TEMPEST_MARK".to_owned(), "from-tempest".to_owned())]),
        labels: labels(with),
        cols: 100,
        rows: 30,
    }
}

#[test]
fn runs_attaches_types_and_detaches() {
    let Some(scratch) = Scratch::start("io") else {
        return;
    };
    let client = &scratch.client;
    let terminal = client
        .run(shell(
            "echo \"mark=$TEMPEST_MARK\"; read line; echo \"got $line\"; sleep 30",
            &[("tempest.kind", "shell")],
        ))
        .unwrap();
    assert!(terminal.is_live());
    assert!(terminal.pid.is_some());
    assert_eq!(terminal.labels["tempest.kind"], "shell");

    let (sink, stream, _closed) = collector();
    let attachment = client.attach(&terminal.address, 100, 30, 100, sink).unwrap();
    // The first paint shows what was printed before anyone was looking.
    assert!(read_until(&stream, "mark=from-tempest").contains("mark=from-tempest"));
    attachment.write(b"hello\n");
    read_until(&stream, "got hello");

    // Detached, the program runs on and can be read and attached again.
    drop(attachment);
    assert!(client.get(&terminal.address).unwrap().is_live());
    assert!(client.read(&terminal.address, 20).unwrap().contains("got hello"));
    let (sink, stream, closed) = collector();
    let again = client.attach(&terminal.address, 100, 30, 100, sink).unwrap();
    read_until(&stream, "got hello");

    client.kill(&terminal.address).unwrap();
    let reason = closed.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(reason["reason"], "killed", "{reason}");
    drop(again);
}

#[test]
fn a_viewers_size_reaches_the_program() {
    let Some(scratch) = Scratch::start("size") else {
        return;
    };
    let client = &scratch.client;
    let terminal = client
        .run(shell("trap 'stty size' WINCH; echo ready; while :; do sleep 0.1; done", &[]))
        .unwrap();
    let (sink, stream, _closed) = collector();
    let attachment = client.attach(&terminal.address, 100, 30, 0, sink).unwrap();
    read_until(&stream, "ready");
    attachment.resize(132, 50);
    read_until(&stream, "50 132");
    assert_eq!(
        (client.get(&terminal.address).unwrap().cols, client.get(&terminal.address).unwrap().rows),
        (132, 50)
    );
    client.kill(&terminal.address).unwrap();
}

#[test]
fn lists_by_label_and_survives_the_client_going_away() {
    let Some(scratch) = Scratch::start("list") else {
        return;
    };
    let ours = labels(&[("tempest.terminal", "11111111-2222-3333-4444-555555555555")]);
    let started = scratch
        .client
        .run(shell(
            "sleep 30",
            &[
                ("tempest.terminal", "11111111-2222-3333-4444-555555555555"),
                ("tempest.workspace", "/ws/a"),
            ],
        ))
        .unwrap();
    scratch.client.run(shell("sleep 30", &[("someone", "else")])).unwrap();

    // A second connection, as a relaunched app would make.
    let later = scratch.reconnect();
    let found = later.list(&ours).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].address, started.address);
    assert_eq!(found[0].labels["tempest.workspace"], "/ws/a");
    assert_eq!(later.list(&BTreeMap::new()).unwrap().len(), 2);

    later.label(&started.address, &labels(&[("tempest.session", "abc")])).unwrap();
    assert_eq!(scratch.client.get(&started.address).unwrap().labels["tempest.session"], "abc");

    let missing = later.get("t999").unwrap_err();
    assert_eq!(missing.kind(), Some("not_found"), "{missing:?}");
    assert!(matches!(missing, HcError::Refused { .. }));
}

#[test]
fn status_reported_from_inside_a_terminal_arrives_as_events() {
    let Some(scratch) = Scratch::start("status") else {
        return;
    };
    let client = &scratch.client;
    let ours = labels(&[("tempest.kind", "claude")]);
    let (notices, heard) = mpsc::channel();
    let before = client.subscribe(&ours, move |notice| drop(notices.send(notice))).unwrap();
    assert!(before.is_empty());

    // What a hook does: a child process writes OSC 7501 to the terminal.
    let script = "read go; (printf '\\033]7501;state=working:app=claude\\033\\\\' > /dev/tty); read go; \
                  (printf '\\033]7501;state=blocked:kind=permission:app=claude\\033\\\\' > /dev/tty); sleep 30";
    let terminal = client.run(shell(script, &[("tempest.kind", "claude")])).unwrap();
    let (sink, _stream, _closed) = collector();
    let attachment = client.attach(&terminal.address, 100, 30, 0, sink).unwrap();

    let next = |kind: &str| loop {
        match heard
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|_| panic!("no {kind} event"))
        {
            HcNotice::Event(event) if event.kind == kind => break event,
            _ => {}
        }
    };
    assert_eq!(next("created").terminal.as_deref(), Some(terminal.address.as_str()));

    attachment.write(b"\n");
    let working = next("status");
    assert_eq!(working.data["status"]["state"], "working");
    assert_eq!(working.data["status"]["app"], "claude");

    attachment.write(b"\n");
    let blocked = next("status");
    assert_eq!(blocked.data["status"]["state"], "blocked");
    assert_eq!(blocked.data["status"]["kind"], "permission");
    // Leaving "working" ended a turn; that arrives in the same frame.
    let turn = next("turn");
    assert_eq!(
        (turn.data["turn"].clone(), turn.data["state"].clone()),
        (1.into(), "blocked".into())
    );

    // The core remembers it for whoever asks later, with the turn counted.
    let now = client.get(&terminal.address).unwrap();
    let status = now.status.unwrap();
    assert_eq!((status.state.as_str(), status.kind.as_deref()), ("blocked", Some("permission")));
    assert_eq!(now.turn, 1);
    assert!(now.status_ms.is_some());
}

#[test]
fn a_dropped_connection_fails_calls_and_closes_streams() {
    let Some(scratch) = Scratch::start("drop") else {
        return;
    };
    let other = scratch.reconnect();
    let terminal = other.run(shell("sleep 30", &[])).unwrap();
    let (sink, _stream, closed) = collector();
    let _attachment = other.attach(&terminal.address, 100, 30, 0, sink).unwrap();
    let (notices, heard) = mpsc::channel();
    other.subscribe(&BTreeMap::new(), move |notice| drop(notices.send(notice))).unwrap();

    scratch.client.stop_server().unwrap();
    assert_eq!(
        closed
            .recv_timeout(Duration::from_secs(10))
            .ok()
            .map(|reason| reason.is_object() || reason.is_null()),
        Some(true)
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while other.is_connected() {
        assert!(Instant::now() < deadline, "never noticed the core going away");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(other.get(&terminal.address), Err(HcError::Disconnected));
    assert!(heard.try_iter().any(|notice| notice == HcNotice::Resync));
}
