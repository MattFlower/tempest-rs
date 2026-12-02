//! The registry against the stand-in language server. Skipped when
//! `python3` is not installed.

use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempest_lsp::install::Installer;
use tempest_lsp::recipes::{Installer as Spec, Recipe};
use tempest_lsp::registry::{Registry, RegistryEvents, ServerState};
use tempest_lsp::server::Status;

static RECIPES: [Recipe; 3] = [
    Recipe {
        name: "fake-ls",
        language_ids: &["fake", "fakescript"],
        installer: Spec::System { binary: "fake-ls" },
        args: &[],
    },
    Recipe {
        name: "ghost-ls",
        language_ids: &["ghost"],
        installer: Spec::System { binary: "ghost-ls" },
        args: &[],
    },
    Recipe {
        name: "watch-ls",
        language_ids: &["watch"],
        installer: Spec::System { binary: "fake-ls" },
        args: &["--watch"],
    },
];

#[derive(Clone, Default)]
struct Recorder {
    states: Arc<Mutex<Vec<ServerState>>>,
    diagnostics: Arc<Mutex<Vec<(String, Value)>>>,
}

impl RegistryEvents for Recorder {
    fn state(&self, state: ServerState) {
        self.states.lock().unwrap().push(state);
    }
    fn diagnostics(
        &self,
        _server_id: String,
        uri: String,
        _version: Option<i64>,
        diagnostics: Value,
    ) {
        self.diagnostics.lock().unwrap().push((uri, diagnostics));
    }
}

fn wait_for<T>(what: &str, look: impl Fn() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

impl Recorder {
    fn statuses(&self) -> Vec<Status> {
        self.states.lock().unwrap().iter().map(|state| state.status).collect()
    }

    /// Wait for diagnostics for `uri` saying `message`.
    fn saw(&self, uri: &str, message: &str) {
        wait_for(&format!("diagnostics {message:?} for {uri}"), || {
            let all = self.diagnostics.lock().unwrap();
            all.iter()
                .any(|(seen, list)| seen == uri && list[0]["message"] == message)
                .then_some(())
        });
    }
}

/// A registry whose "fake-ls" is the Python stand-in.
fn registry(dir: &std::path::Path, events: Recorder) -> Option<Registry> {
    let python = std::process::Command::new("python3").arg("--version").output().ok()?;
    if !python.status.success() {
        return None;
    }
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake_server.py");
    let launcher = bin.join("fake-ls");
    std::fs::write(&launcher, format!("#!/bin/sh\nexec python3 '{script}' \"$@\"\n")).unwrap();
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
    let search_path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let installer = Installer::new(dir.join("lsp"), search_path.clone());
    Some(Registry::new(&RECIPES, installer, search_path, Box::new(events)))
}

const WS: &str = "/ws/app";

#[test]
fn a_server_starts_on_first_open_and_follows_the_documents() {
    let dir = tempfile::tempdir().unwrap();
    let events = Recorder::default();
    let Some(registry) = registry(dir.path(), events.clone()) else {
        eprintln!("skipped: python3 is not installed");
        return;
    };
    assert!(
        !registry.did_open(WS, "file:///ws/app/x.txt", "plaintext", 1, ""),
        "no server for plain text"
    );
    assert!(registry.states().is_empty());

    // Opening returns at once; the document is edited while the server starts.
    assert!(registry.did_open(WS, "file:///ws/app/a.fake", "fake", 1, "first"));
    registry.did_change(WS, "file:///ws/app/a.fake", "fake", 2, "second");
    let state = registry.state(WS, "fake").unwrap();
    assert_eq!((state.id.as_str(), state.server_name.as_str()), ("/ws/app::fake-ls", "fake-ls"));

    // Once ready, the server is told of the document as it is now.
    events.saw("file:///ws/app/a.fake", "seen second");
    let ready = wait_for("ready", || {
        registry.state(WS, "fake").filter(|state| state.status == Status::Ready)
    });
    assert!(ready.pid.is_some() && ready.last_error.is_none());
    // Each change is announced once; the last adds the process id.
    assert_eq!(events.statuses(), [Status::Starting, Status::Ready, Status::Ready]);

    // A second language of the same recipe shares the server.
    assert!(registry.did_open(WS, "file:///ws/app/b.fs", "fakescript", 1, "other"));
    events.saw("file:///ws/app/b.fs", "seen other");
    assert_eq!(registry.states().len(), 1);
    assert_eq!(registry.live_pids(), [("/ws/app::fake-ls".to_owned(), ready.pid.unwrap())]);

    // Requests reach it.
    let echoed =
        registry.request(WS, "fake", "test/echo", json!({ "n": 1 }), Duration::from_secs(10));
    assert_eq!(echoed.unwrap().unwrap(), json!({ "n": 1 }));
    assert!(
        registry
            .request("/elsewhere", "fake", "test/echo", Value::Null, Duration::from_secs(1))
            .is_none()
    );
    assert!(registry.log("/ws/app::fake-ls").iter().any(|line| line == "fake server starting"));

    // Formatting: the server is sent the text, and its edits are applied to it.
    let process = registry.ready_process(WS, "fake").unwrap();
    let capabilities = process.capabilities().unwrap();
    assert!(tempest_lsp::edits::advertises_formatting(&capabilities, false));
    assert!(tempest_lsp::edits::advertises_formatting(&capabilities, true));
    assert_eq!(tempest_lsp::features::on_type_formatting_triggers(&capabilities), [';', '\n']);
    let text = "let héllo = 1;\nsecond\n";
    registry.did_change(WS, "file:///ws/app/a.fake", "fake", 3, text);
    let params = json!({ "textDocument": { "uri": "file:///ws/app/a.fake" }, "options": { "tabSize": 4, "insertSpaces": true } });
    let edits = registry
        .request(WS, "fake", "textDocument/formatting", params, Duration::from_secs(10))
        .unwrap()
        .unwrap();
    assert_eq!(
        tempest_lsp::edits::apply_text_edits(text, &edits).unwrap(),
        "LET HÉLLO = 1;\nsecond\n"
    );
    // Range formatting touches only the requested span.
    let range_params = json!({
        "textDocument": { "uri": "file:///ws/app/a.fake" },
        "range": { "start": { "line": 1, "character": 0 }, "end": { "line": 1, "character": 6 } },
        "options": { "tabSize": 4, "insertSpaces": true },
    });
    let range_edits = registry
        .request(WS, "fake", "textDocument/rangeFormatting", range_params, Duration::from_secs(10))
        .unwrap()
        .unwrap();
    assert_eq!(
        tempest_lsp::edits::apply_text_edits(text, &range_edits).unwrap(),
        "let héllo = 1;\nSECOND\n"
    );
    // On-type formatting formats on the advertised trigger character.
    let typed = "let x=1;\n";
    registry.did_change(WS, "file:///ws/app/a.fake", "fake", 4, typed);
    let on_type_params = json!({
        "textDocument": { "uri": "file:///ws/app/a.fake" },
        "position": { "line": 0, "character": 8 },
        "ch": ";",
        "options": { "tabSize": 4, "insertSpaces": true },
    });
    let on_type_edits = registry
        .request(
            WS,
            "fake",
            "textDocument/onTypeFormatting",
            on_type_params,
            Duration::from_secs(10),
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        tempest_lsp::edits::apply_text_edits(typed, &on_type_edits).unwrap(),
        "let x = 1;\n"
    );
    registry.did_change(WS, "file:///ws/app/a.fake", "fake", 5, "second");

    // Another workspace gets a server of its own.
    registry.did_open("/ws/other", "file:///ws/other/c.fake", "fake", 1, "c");
    events.saw("file:///ws/other/c.fake", "seen c");
    assert_eq!(registry.states().len(), 2);

    // Restart: a new process, told again of the documents still open.
    registry.did_close(WS, "file:///ws/app/b.fs", "fakescript");
    events.diagnostics.lock().unwrap().clear();
    registry.restart("/ws/app::fake-ls");
    events.saw("file:///ws/app/a.fake", "seen second");
    let again = wait_for("ready again", || {
        registry.state(WS, "fake").filter(|state| state.status == Status::Ready)
    });
    assert_eq!(again.restart_count, 1);
    assert_ne!(again.pid, ready.pid);
    std::thread::sleep(Duration::from_millis(200));
    let seen = events.diagnostics.lock().unwrap().clone();
    assert!(
        !seen.iter().any(|(uri, _)| uri.ends_with("b.fs")),
        "a closed document is not replayed"
    );
    // The old process ending is not taken for a crash of the new one.
    assert_eq!(registry.state(WS, "fake").unwrap().status, Status::Ready);

    // Stopping a workspace clears its diagnostics and forgets its server.
    events.diagnostics.lock().unwrap().clear();
    registry.stop_workspace(WS);
    assert!(registry.state(WS, "fake").is_none());
    assert_eq!(
        *events.diagnostics.lock().unwrap(),
        [("file:///ws/app/a.fake".to_owned(), json!([]))]
    );
    assert_eq!(events.states.lock().unwrap().last().unwrap().status, Status::Stopped);
    assert_eq!(registry.states().len(), 1);
    registry.stop_all();
    assert!(registry.states().is_empty());
}

#[test]
fn a_document_open_in_two_tabs_is_followed_until_both_are_closed() {
    let dir = tempfile::tempdir().unwrap();
    let events = Recorder::default();
    let Some(registry) = registry(dir.path(), events.clone()) else {
        eprintln!("skipped: python3 is not installed");
        return;
    };
    const URI: &str = "file:///ws/app/a.fake";
    // What the server holds of the document: its text, its version, and
    // how many times it was told the document was opened.
    let held = || {
        let answer = registry
            .request(WS, "fake", "test/document", json!({ "uri": URI }), Duration::from_secs(10))
            .unwrap()
            .unwrap();
        (!answer.is_null()).then(|| {
            (
                answer["text"].as_str().unwrap().to_owned(),
                answer["version"].as_i64().unwrap(),
                answer["opened"].as_i64().unwrap(),
            )
        })
    };
    assert!(registry.did_open(WS, URI, "fake", 1, "first"));
    events.saw(URI, "seen first");
    registry.did_change(WS, URI, "fake", 5, "typed in one tab");
    assert_eq!(registry.document_version(WS, "fake", URI), Some(5));

    // A second tab on it: the server is not told it is opened again, and
    // keeps what the first tab told it.
    assert!(registry.did_open(WS, URI, "fake", 1, "first"));
    assert_eq!(held(), Some(("typed in one tab".to_owned(), 5, 1)));
    // The second tab counts its versions from 1; the server's never go back.
    registry.did_change(WS, URI, "fake", 2, "typed in the other");
    assert_eq!(held(), Some(("typed in the other".to_owned(), 6, 1)));

    // One tab closes: the document stays open, and the other's changes
    // still reach the server.
    registry.did_close(WS, URI, "fake");
    assert_eq!(held(), Some(("typed in the other".to_owned(), 6, 1)));
    registry.did_change(WS, URI, "fake", 3, "typed after the first closed");
    assert_eq!(held(), Some(("typed after the first closed".to_owned(), 7, 1)));

    // A restart tells the new process of it once.
    registry.restart("/ws/app::fake-ls");
    wait_for("the document is replayed", || {
        held_or_none(&registry, URI).filter(|(_, _, opened)| *opened == 1)
    });

    // The last tab closes: now the server is told, and forgets it.
    registry.did_close(WS, URI, "fake");
    assert_eq!(held(), None);
    assert_eq!(registry.document_version(WS, "fake", URI), None);
    registry.did_change(WS, URI, "fake", 9, "no one has it open");
    assert_eq!(held(), None);
    registry.stop_all();
}

/// As the server holds a document, or `None` while it is not ready or
/// does not have it.
fn held_or_none(registry: &Registry, uri: &str) -> Option<(String, i64, i64)> {
    let answer = registry
        .request(WS, "fake", "test/document", json!({ "uri": uri }), Duration::from_secs(10))?
        .ok()?;
    Some((
        answer["text"].as_str()?.to_owned(),
        answer["version"].as_i64()?,
        answer["opened"].as_i64()?,
    ))
}

#[test]
fn a_server_that_cannot_be_found_is_an_error_that_can_be_retried() {
    let dir = tempfile::tempdir().unwrap();
    let events = Recorder::default();
    let Some(registry) = registry(dir.path(), events.clone()) else {
        return;
    };
    assert!(registry.did_open(WS, "file:///ws/app/g.ghost", "ghost", 1, "boo"));
    let failed = wait_for("the error", || {
        registry.state(WS, "ghost").filter(|state| state.status == Status::Error)
    });
    assert_eq!(
        failed.last_error.as_deref(),
        Some("ghost-ls requires ghost-ls on PATH; not found.")
    );
    assert_eq!(
        registry.log("/ws/app::ghost-ls"),
        ["ghost-ls requires ghost-ls on PATH; not found."]
    );
    assert!(
        registry.request(WS, "ghost", "test/echo", Value::Null, Duration::from_secs(1)).is_none()
    );

    // The user installs it and retries: the open document is still known.
    let launcher = dir.path().join("bin/ghost-ls");
    std::fs::copy(dir.path().join("bin/fake-ls"), &launcher).unwrap();
    registry.restart("/ws/app::ghost-ls");
    events.saw("file:///ws/app/g.ghost", "seen boo");
    let ready = wait_for("ready", || {
        registry.state(WS, "ghost").filter(|state| state.status == Status::Ready)
    });
    assert_eq!((ready.restart_count, ready.last_error), (1, None));
    registry.stop_all();
}

#[test]
fn running_server_formatting_capability_is_reported_per_language() {
    let dir = tempfile::tempdir().unwrap();
    let events = Recorder::default();
    let Some(registry) = registry(dir.path(), events) else {
        return;
    };
    // Before any server runs, the answer is unknown (`None`).
    assert_eq!(registry.any_running_server_advertises_formatting("fake"), None);
    assert_eq!(registry.any_running_server_advertises_formatting("fakescript"), None);
    assert_eq!(registry.any_running_server_advertises_formatting("ghost"), None);

    // fake-ls advertises documentFormattingProvider and serves both fake and fakescript.
    assert!(registry.did_open(WS, "file:///ws/app/a.fake", "fake", 1, "x"));
    // Wait until the ready process is stored in the entry (not just Status::Ready,
    // which arrives before `entry.process` is installed).
    wait_for("fake-ls ready process", || registry.ready_process(WS, "fake"));
    assert_eq!(registry.any_running_server_advertises_formatting("fake"), Some(true));
    assert_eq!(registry.any_running_server_advertises_formatting("fakescript"), Some(true));
    assert_eq!(
        registry.state(WS, "fake").and_then(|state| state.advertises_formatting),
        Some(true)
    );
    assert_eq!(registry.any_running_server_advertises_formatting("ghost"), None);

    // A ready server that advertises no formatting reports Some(false).
    let no_format = dir.path().join("bin/ghost-ls");
    std::fs::write(
        &no_format,
        concat!(
            "#!/usr/bin/env python3\n",
            "import json, sys\n",
            "def read():\n",
            "    n = 0\n",
            "    while True:\n",
            "        line = sys.stdin.buffer.readline()\n",
            "        if not line: return None\n",
            "        if line in (b'\\r\\n', b'\\n'): break\n",
            "        if line.lower().startswith(b'content-length:'): n = int(line.split(b':')[1])\n",
            "    return json.loads(sys.stdin.buffer.read(n))\n",
            "while True:\n",
            "    msg = read()\n",
            "    if msg is None: break\n",
            "    if msg.get('method') == 'initialize':\n",
            "        body = json.dumps({'jsonrpc': '2.0', 'id': msg['id'], 'result': {'capabilities': {}}}).encode()\n",
            "        sys.stdout.buffer.write(f'Content-Length: {len(body)}\\r\\n\\r\\n'.encode() + body)\n",
            "        sys.stdout.buffer.flush()\n",
            "    elif msg.get('method') == 'exit':\n",
            "        break\n",
        ),
    )
    .unwrap();
    std::fs::set_permissions(&no_format, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(registry.did_open(WS, "file:///ws/app/a.ghost", "ghost", 1, "x"));
    wait_for("ghost-ls ready process", || registry.ready_process(WS, "ghost"));
    assert_eq!(registry.any_running_server_advertises_formatting("ghost"), Some(false));
    assert_eq!(
        registry.state(WS, "ghost").and_then(|state| state.advertises_formatting),
        Some(false)
    );
    registry.stop_all_and_wait();
}

#[test]
fn a_server_that_stops_reading_fails_without_holding_up_the_registry() {
    let dir = tempfile::tempdir().unwrap();
    let events = Recorder::default();
    let Some(registry) = registry(dir.path(), events.clone()) else {
        return;
    };
    let uri = "file:///ws/app/stuck.fake";
    assert!(registry.did_open(WS, uri, "fake", 1, "first"));
    wait_for("ready", || registry.state(WS, "fake").filter(|state| state.status == Status::Ready));
    // Not answered: the server sleeps without reading.
    let _ = registry.request(WS, "fake", "test/stopReading", Value::Null, Duration::from_millis(1));
    // Edits pile up until its queue is full, under the registry's lock:
    // the failure is said without taking that lock again.
    let big = "x".repeat(16 * 1024);
    for version in 2..2_000 {
        registry.did_change(WS, uri, "fake", version, &big);
        if registry.state(WS, "fake").is_some_and(|state| state.status == Status::Error) {
            break;
        }
    }
    let failed = wait_for("the error", || {
        registry.state(WS, "fake").filter(|state| state.status == Status::Error)
    });
    assert_eq!(
        failed.last_error.as_deref(),
        Some("fake-ls stopped reading its messages and was ended")
    );
    // Restarted, it is told of the document as it is now.
    registry.restart("/ws/app::fake-ls");
    wait_for("ready again", || {
        registry.state(WS, "fake").filter(|state| state.status == Status::Ready)
    });
    registry.stop_all();
}

#[test]
fn a_formatting_request_is_about_the_text_sent_with_it_whatever_else_syncs() {
    let dir = tempfile::tempdir().unwrap();
    let Some(registry) = registry(dir.path(), Recorder::default()) else {
        return;
    };
    let uri = "file:///ws/app/race.fake";
    assert!(registry.did_open(WS, uri, "fake", 1, "typed"));
    wait_for("ready", || registry.state(WS, "fake").filter(|state| state.status == Status::Ready));
    // Normal syncs of other text keep coming from another thread while the
    // formatter sends its snapshot and asks. Were they not ordered with the
    // formatter's, one would land between its didChange and its request,
    // and the server would format the text of the sync instead.
    // Stopped and joined however the test ends, a failed assertion too.
    struct Syncing(Arc<std::sync::atomic::AtomicBool>, Option<std::thread::JoinHandle<()>>);
    impl Drop for Syncing {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(thread) = self.1.take() {
                let _ = thread.join();
            }
        }
    }
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let syncing = {
        let (registry, stop) = (registry.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut version = 2;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                registry.did_change(WS, uri, "fake", version, "synced");
                version += 1;
                // Not so fast that the server's queue fills.
                std::thread::sleep(Duration::from_micros(20));
            }
        })
    };
    let syncing = Syncing(stop, Some(syncing));
    // Not certain to land a sync in the gap on every run, were the lock
    // taken away: over a thousand rounds it did on each of six runs.
    for round in 0..1000 {
        let text = format!("saved {round}");
        let snapshot = tempest_lsp::registry::DocumentSnapshot {
            workspace_path: WS,
            uri,
            language_id: "fake",
            text: &text,
        };
        let params = json!({ "textDocument": { "uri": uri }, "options": {} });
        let answer = registry
            .request_with_text(
                snapshot,
                "textDocument/formatting",
                params,
                Duration::from_secs(5),
                || true,
            )
            .expect("a ready server")
            .expect("an answer");
        assert_eq!(answer[0]["newText"], text.to_uppercase(), "round {round}");
    }
    drop(syncing);
    registry.stop_all_and_wait();
}

#[test]
fn files_changed_on_disk_reach_the_server_that_asked_and_those_watching_them() {
    let dir = tempfile::tempdir().unwrap();
    let Some(registry) = registry(dir.path(), Recorder::default()) else {
        return;
    };
    assert!(registry.did_open(WS, "file:///ws/app/a.fake", "fake", 1, "a"));
    assert!(registry.did_open(WS, "file:///ws/app/a.watch", "watch", 1, "a"));
    for language in ["fake", "watch"] {
        wait_for("ready", || {
            registry.state(WS, language).filter(|state| state.status == Status::Ready)
        });
    }
    let watch_ready =
        || registry.log("/ws/app::watch-ls").iter().any(|line| line.ends_with("registered"));
    wait_for("watch-ls to register", || watch_ready().then_some(()));
    let watched = |language: &str| {
        registry
            .request(WS, language, "test/watched", Value::Null, Duration::from_secs(5))
            .unwrap()
            .unwrap()
    };
    let changed = [
        ("/ws/app/b.fake".to_owned(), tempest_lsp::watched::FileChange::Changed),
        ("/ws/app/sub/c.watch".to_owned(), tempest_lsp::watched::FileChange::Changed),
    ];
    // The fake server asked for the rename and registered nothing: it is
    // told of every file. watch-ls registered `**/*.watch`: only that.
    registry.files_changed(WS, "fake", &changed);
    assert_eq!(
        watched("fake"),
        json!([
            { "uri": "file:///ws/app/b.fake", "type": 2 },
            { "uri": "file:///ws/app/sub/c.watch", "type": 2 },
        ])
    );
    assert_eq!(watched("watch"), json!([{ "uri": "file:///ws/app/sub/c.watch", "type": 2 }]));
    // Another workspace's servers hear nothing.
    registry.files_changed("/ws/other", "fake", &changed);
    assert_eq!(watched("fake").as_array().unwrap().len(), 2);
    registry.stop_all_and_wait();
}
