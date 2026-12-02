//! A server process against a stand-in language server written in Python.
//! Skipped when `python3` is not installed.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempest_lsp::server::{Events, RequestError, ServerProcess, SpawnConfig, Status};

#[derive(Default)]
struct Seen {
    statuses: Vec<(Status, Option<String>)>,
    diagnostics: Vec<(String, Value)>,
    log: Vec<String>,
}

#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Seen>>);

impl Events for Recorder {
    fn status(&self, status: Status, error: Option<String>) {
        self.0.lock().unwrap().statuses.push((status, error));
    }
    fn diagnostics(&self, uri: String, _version: Option<i64>, diagnostics: Value) {
        self.0.lock().unwrap().diagnostics.push((uri, diagnostics));
    }
    fn log(&self, line: &str) {
        self.0.lock().unwrap().log.push(line.to_owned());
    }
}

impl Recorder {
    fn wait_for<T>(&self, what: &str, look: impl Fn(&Seen) -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(found) = look(&self.0.lock().unwrap()) {
                return found;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn statuses(&self) -> Vec<Status> {
        self.0.lock().unwrap().statuses.iter().map(|(status, _)| *status).collect()
    }
}

fn python() -> Option<String> {
    let found = std::process::Command::new("python3").arg("--version").output().ok()?;
    found.status.success().then(|| "python3".to_owned())
}

fn config(extra: &[&str]) -> Option<SpawnConfig> {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake_server.py");
    let mut command = vec![python()?, script.to_owned()];
    command.extend(extra.iter().map(|arg| arg.to_string()));
    Some(SpawnConfig {
        name: "fake-server".into(),
        command,
        root_uri: "file:///ws/app".into(),
        workspace_folder_name: "app".into(),
        language_id: "rust".into(),
        ..Default::default()
    })
}

const SOON: Duration = Duration::from_secs(10);

#[test]
fn a_server_is_started_talked_to_and_stopped() {
    let Some(config) = config(&[]) else {
        eprintln!("skipped: python3 is not installed");
        return;
    };
    let seen = Recorder::default();
    let server = ServerProcess::start(config, Box::new(seen.clone())).unwrap();
    assert_eq!(server.status(), Status::Ready);
    assert_eq!(seen.statuses(), [Status::Starting, Status::Ready]);
    let capabilities = server.capabilities().unwrap();
    assert_eq!(capabilities["hoverProvider"], json!(true));
    assert_eq!(capabilities["renameProvider"], json!({ "prepareProvider": true }));
    assert!(server.pid().is_some());

    // Requests are answered, with accents and all.
    let params = json!({ "text": "héllo 日本", "n": [1, 2] });
    assert_eq!(server.call("test/echo", params.clone(), SOON).unwrap(), params);
    assert_eq!(
        server.call("test/fail", Value::Null, SOON),
        Err(RequestError::Refused { code: -32000, message: "it failed".into() })
    );

    // Notifications arrive: diagnostics, and log lines from both streams.
    server.notify(
        "textDocument/didOpen",
        json!({ "textDocument": { "uri": "file:///ws/app/a.rs", "text": "fn a() {}" } }),
    );
    let (uri, diagnostics) = seen.wait_for("diagnostics", |seen| seen.diagnostics.first().cloned());
    assert_eq!(uri, "file:///ws/app/a.rs");
    assert_eq!(diagnostics, json!([{ "message": "seen fn a() {}" }]));
    seen.wait_for("the stderr line", |seen| {
        seen.log.iter().any(|line| line == "fake server starting").then_some(())
    });
    seen.wait_for("the log message", |seen| {
        seen.log.iter().any(|line| line == "[window/logMessage] ready to go").then_some(())
    });
    // The server's own question was answered, one setting per item.
    seen.wait_for("the configuration answer", |seen| {
        seen.log.iter().any(|line| line.ends_with("configuration: [null, null]")).then_some(())
    });
    assert!(server.log_lines().len() >= 3);

    // A request given up on is cancelled at the server.
    let slow = server.request("test/slow", Value::Null).unwrap();
    slow.cancel();
    assert_eq!(
        server.call("test/slow", Value::Null, Duration::from_millis(100)),
        Err(RequestError::TimedOut)
    );
    let cancelled = server.call("test/cancelled", Value::Null, SOON).unwrap();
    assert_eq!(cancelled.as_array().unwrap().len(), 2, "{cancelled}");

    // A deliberate stop is not a crash.
    server.stop();
    assert_eq!(server.status(), Status::Stopped);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(seen.statuses(), [Status::Starting, Status::Ready, Status::Stopped]);
    assert!(matches!(
        server.call("test/echo", Value::Null, SOON),
        Err(RequestError::NotRunning(_))
    ));
}

#[test]
fn a_crash_fails_what_was_waiting_and_is_reported() {
    let Some(config) = config(&[]) else {
        return;
    };
    let seen = Recorder::default();
    let server = ServerProcess::start(config, Box::new(seen.clone())).unwrap();
    let waiting = server.request("test/slow", Value::Null).unwrap();
    server.notify("test/crash", Value::Null);
    assert_eq!(
        waiting.wait(SOON),
        Err(RequestError::NotRunning("Server exited with code 3".into()))
    );
    let error = seen.wait_for("the error status", |seen| {
        seen.statuses.iter().find(|(status, _)| *status == Status::Error).cloned()
    });
    assert_eq!(error.1.as_deref(), Some("Server exited unexpectedly (code 3)"));
    assert_eq!(server.status(), Status::Error);
    // Once reaped it has no process id, so nothing samples its memory.
    assert_eq!(server.pid(), None);
}

#[test]
fn a_server_that_stops_reading_is_ended_and_marked_failed() {
    let Some(config) = config(&[]) else {
        eprintln!("skipped: python3 is not installed");
        return;
    };
    let seen = Recorder::default();
    let server = ServerProcess::start(config, Box::new(seen.clone())).unwrap();
    let waiting = server.request("test/slow", Value::Null).unwrap();
    server.notify("test/stopReading", Value::Null);
    // More than the pipe and the queue hold between them.
    let big = "x".repeat(16 * 1024);
    for _ in 0..2_000 {
        server.notify("textDocument/didChange", json!({ "text": big }));
        if server.status() == Status::Error {
            break;
        }
    }
    let error = seen.wait_for("the error status", |seen| {
        seen.statuses.iter().find(|(status, _)| *status == Status::Error).cloned()
    });
    assert_eq!(error.1.as_deref(), Some("fake-server stopped reading its messages and was ended"));
    // Ended: what waited is let go, and nothing more is sent to it.
    assert!(matches!(waiting.wait(SOON), Err(RequestError::NotRunning(_))));
    assert!(matches!(server.request("test/echo", Value::Null), Err(RequestError::NotRunning(_))));
    seen.wait_for("the process to be reaped", |_| server.pid().is_none().then_some(()));
    // The reason stays: the exit that follows is not taken for another.
    assert_eq!(server.status(), Status::Error);
    let errors =
        seen.0.lock().unwrap().statuses.iter().filter(|(s, _)| *s == Status::Error).count();
    assert_eq!(errors, 1);
}

#[test]
fn a_server_that_cannot_start_says_why() {
    let seen = Recorder::default();
    let missing = SpawnConfig {
        name: "ghost-ls".into(),
        command: vec!["/no/such/language-server".into()],
        ..Default::default()
    };
    let error = ServerProcess::start(missing, Box::new(seen.clone())).err().unwrap();
    assert!(error.starts_with("Failed to spawn ghost-ls: "), "{error}");
    assert_eq!(seen.statuses(), [Status::Starting, Status::Error]);

    let Some(config) = config(&["--refuse"]) else {
        return;
    };
    let seen = Recorder::default();
    let error = ServerProcess::start(config, Box::new(seen.clone())).err().unwrap();
    assert_eq!(error, "fake-server failed to initialize: -32603: no thanks");
    assert_eq!(seen.statuses().last(), Some(&Status::Error));
}
