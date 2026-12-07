//! Language servers running on a stand-in SSH host (`herdr-core` `add_machine_via`)
//! against the tests' Python stand-in language server. Skipped when `hc` or
//! `python3` is not installed.

use std::collections::HashSet;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempest_hc::{HcClient, ScratchCore, find_hc};
use tempest_lsp::install::Installer;
use tempest_lsp::recipes::{Installer as Spec, Recipe};
use tempest_lsp::registry::{Registry, RegistryEvents, ServerState};
use tempest_lsp::remote::HcRemoteHost;
use tempest_lsp::server::Status;

static REMOTE_RECIPES: [Recipe; 3] = [
    Recipe {
        name: "fake-ls",
        language_ids: &["fake"],
        installer: Spec::System { binary: "fake-ls" },
        args: &[],
    },
    Recipe {
        name: "fake-npm-ls",
        language_ids: &["fakenpm"],
        installer: Spec::Npm {
            package: "fake-npm-ls",
            version: "1.0.0",
            binary: "fake-npm-ls",
            peers: &[],
        },
        args: &[],
    },
    Recipe {
        name: "missing-npm-ls",
        language_ids: &["missingnpm"],
        installer: Spec::Npm {
            package: "never-installed-pkg",
            version: "9.9.9",
            binary: "definitely-not-installed-ls-binary",
            peers: &[],
        },
        args: &["--stdio"],
    },
];

struct StandInHost {
    client: HcClient,
    machine: String,
    _far: ScratchCore,
    _local: ScratchCore,
    _far_state: tempfile::TempDir,
    _local_state: tempfile::TempDir,
}

impl StandInHost {
    fn start(name: &str) -> Option<Self> {
        let Some(hc) = find_hc(&std::env::var("PATH").unwrap_or_default()) else {
            eprintln!("skipped: hc is not installed");
            return None;
        };
        let python = std::process::Command::new("python3").arg("--version").output().ok()?;
        if !python.status.success() {
            eprintln!("skipped: python3 is not installed");
            return None;
        }
        let local_state = tempfile::Builder::new().prefix("hl").tempdir_in("/tmp").unwrap();
        let far_state = tempfile::Builder::new().prefix("hf").tempdir_in("/tmp").unwrap();
        let pid = std::process::id();
        let local_session = format!("t3-lsp-l-{name}-{pid}");
        let far_session = format!("t3-lsp-f-{name}-{pid}");
        let local = ScratchCore::start(&hc, &local_session, local_state.path()).unwrap();
        let far = ScratchCore::watch_far(&hc, &far_session, far_state.path(), &local);
        let client = local.connect().unwrap();

        let link = far_state.path().join("link.sh");
        std::fs::write(
            &link,
            format!(
                "unset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\nXDG_STATE_HOME={} exec sh -c \"$1\"\n",
                far_state.path().display(),
            ),
        )
        .unwrap();
        let via = format!("sh {}", link.display());
        client.add_machine_via(&via, "box", Some(&far_session)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !client.machines().unwrap().iter().any(|m| m.name == "box" && m.is_connected()) {
            assert!(Instant::now() < deadline, "stand-in host never connected");
            std::thread::sleep(Duration::from_millis(20));
        }
        Some(Self {
            client,
            machine: "box".to_owned(),
            _far: far,
            _local: local,
            _far_state: far_state,
            _local_state: local_state,
        })
    }
}

#[derive(Default)]
struct Seen {
    states: Vec<ServerState>,
    diagnostics: Vec<(String, String, Value)>,
}

#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Seen>>);

impl RegistryEvents for Recorder {
    fn state(&self, state: ServerState) {
        self.0.lock().unwrap().states.push(state);
    }

    fn diagnostics(&self, server_id: String, uri: String, _version: Option<i64>, list: Value) {
        self.0.lock().unwrap().diagnostics.push((server_id, uri, list));
    }
}

impl Recorder {
    fn wait_for<T>(&self, what: &str, look: impl Fn(&Seen) -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(found) = look(&self.0.lock().unwrap()) {
                return found;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn write_fake_ls(path: &Path) {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake_server.py");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, format!("#!/bin/sh\nexec python3 '{script}' \"$@\"\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

const SOON: Duration = Duration::from_secs(10);

#[test]
fn remote_language_server_runs_over_herdr_core() {
    let Some(host) = StandInHost::start("basic") else {
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    let remote_ws = root.join("remote-app");
    std::fs::create_dir_all(&remote_ws).unwrap();
    let remote_ws_str = remote_ws.to_string_lossy().into_owned();
    let host_ws = format!("ssh://{}{}", host.machine, remote_ws_str);

    let remote_bin = root.join("remote-bin");
    write_fake_ls(&remote_bin.join("fake-ls"));

    let seen = Recorder::default();
    let installer = Installer::new(root.join("local-lsp"), String::new());
    let remote = Arc::new(
        HcRemoteHost::new(host.client.clone())
            .with_extra_path(remote_bin.to_string_lossy().into_owned()),
    );
    let registry = Registry::new(&REMOTE_RECIPES, installer, String::new(), Box::new(seen.clone()))
        .with_remote_host(remote);

    let host_file = format!("{host_ws}/a.fake");
    let uri = tempest_lsp::document_uri(&host_file);
    assert_eq!(uri, tempest_lsp::file_uri(&format!("{remote_ws_str}/a.fake")));

    assert!(registry.did_open(&host_ws, &uri, "fake", 1, "hello world\nsecond\n"));
    let ready = seen.wait_for("remote server ready with pid", |seen| {
        seen.states.iter().find(|s| s.status == Status::Ready && s.pid.is_some()).cloned()
    });
    assert_eq!(ready.workspace_path, host_ws);
    assert_eq!(ready.server_name, "fake-ls");
    assert!(ready.pid.is_some());
    assert!(
        seen.0.lock().unwrap().states.iter().all(|s| s.status != Status::Installing),
        "remote servers must never enter Installing"
    );

    // Diagnostics arrive with the host's file:// URI and host-qualified server id.
    let (server_id, diag_uri, diags) =
        seen.wait_for("diagnostics", |seen| seen.diagnostics.first().cloned());
    assert_eq!(server_id, format!("{host_ws}::fake-ls"));
    assert_eq!(diag_uri, uri);
    assert_eq!(diags, json!([{ "message": "seen hello world\nsecond\n" }]));

    // Requests with UTF-8 / emoji cross the stdio bridge cleanly.
    let echoed = registry
        .request(&host_ws, "fake", "test/echo", json!({ "msg": "héllo 🚀" }), SOON)
        .unwrap()
        .unwrap();
    assert_eq!(echoed, json!({ "msg": "héllo 🚀" }));

    // Document updates reach the remote server.
    registry.did_change(&host_ws, &uri, "fake", 2, "updated line\nsecond\n");
    let doc = registry
        .request(&host_ws, "fake", "test/document", json!({ "uri": uri }), SOON)
        .unwrap()
        .unwrap();
    assert_eq!(doc["text"], "updated line\nsecond\n");
    assert_eq!(doc["version"], 2);

    // Formatting over the remote LSP works.
    let edits = registry
        .request(
            &host_ws,
            "fake",
            "textDocument/formatting",
            json!({ "textDocument": { "uri": uri }, "options": { "tabSize": 4, "insertSpaces": true } }),
            SOON,
        )
        .unwrap()
        .unwrap();
    let formatted = tempest_lsp::edits::apply_text_edits("updated line\nsecond\n", &edits).unwrap();
    assert_eq!(formatted, "UPDATED LINE\nsecond\n");

    // Remote PIDs are kept separate from local PIDs and sampled on the remote host.
    assert!(registry.live_pids().is_empty(), "remote server PID must not be in local live_pids");
    let remote_pids = registry.live_remote_pids();
    assert_eq!(remote_pids.get("box").map(Vec::len), Some(1));
    let wanted = HashSet::from([server_id.clone()]);
    let samples = registry.sample_memory_matching(&wanted);
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0].server_id, server_id);
    assert!(samples[0].rss_bytes.is_some_and(|bytes| bytes > 0), "{samples:?}");

    // Stopping the machine shuts down its remote servers cleanly.
    registry.stop_machine("box");
    seen.wait_for("stopped", |seen| {
        seen.states.iter().find(|s| s.status == Status::Stopped).cloned()
    });
    assert!(registry.live_remote_pids().is_empty());
}

#[test]
fn remote_missing_server_reports_clear_error_without_installing() {
    let Some(host) = StandInHost::start("missing") else {
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    let remote_ws = root.join("ws");
    std::fs::create_dir_all(&remote_ws).unwrap();
    let host_ws = format!("ssh://{}{}", host.machine, remote_ws.display());

    let seen = Recorder::default();
    let installer = Installer::new(root.join("local-lsp"), String::new());
    let remote = Arc::new(HcRemoteHost::new(host.client.clone()));
    let registry = Registry::new(&REMOTE_RECIPES, installer, String::new(), Box::new(seen.clone()))
        .with_remote_host(remote);

    let uri = tempest_lsp::document_uri(&format!("{host_ws}/a.missing"));
    assert!(registry.did_open(&host_ws, &uri, "missingnpm", 1, "hi\n"));
    let failed = seen.wait_for("error state", |seen| {
        seen.states.iter().find(|s| s.status == Status::Error).cloned()
    });
    let err = failed.last_error.unwrap_or_default();
    assert!(err.contains("box"), "error should name host: {err}");
    assert!(
        err.contains("Automatic LSP installation is disabled on SSH hosts"),
        "error should explain why it was not installed: {err}"
    );
    assert!(
        seen.0.lock().unwrap().states.iter().all(|s| s.status != Status::Installing),
        "must never enter Installing on an SSH host"
    );
    assert!(!root.join("local-lsp/package.json").exists(), "must not install locally");
}

#[test]
fn remote_npm_server_prefers_project_node_modules() {
    let Some(host) = StandInHost::start("npm") else {
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    let remote_ws = root.join("js-app");
    write_fake_ls(&remote_ws.join("node_modules/.bin/fake-npm-ls"));
    let host_ws = format!("ssh://{}{}", host.machine, remote_ws.display());

    let seen = Recorder::default();
    let installer = Installer::new(root.join("local-lsp"), String::new());
    let remote = Arc::new(HcRemoteHost::new(host.client.clone()));
    let registry = Registry::new(&REMOTE_RECIPES, installer, String::new(), Box::new(seen.clone()))
        .with_remote_host(remote);

    let uri = tempest_lsp::document_uri(&format!("{host_ws}/index.fakenpm"));
    assert!(registry.did_open(&host_ws, &uri, "fakenpm", 1, "const x = 1;\n"));
    let ready = seen.wait_for("project node_modules server ready", |seen| {
        seen.states.iter().find(|s| s.status == Status::Ready).cloned()
    });
    assert_eq!(ready.server_name, "fake-npm-ls");
    registry.stop_all_and_wait();
}

#[test]
fn remote_restart_errored_recovers_after_reconnect() {
    let Some(host) = StandInHost::start("reconnect") else {
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    let remote_ws = root.join("app");
    std::fs::create_dir_all(&remote_ws).unwrap();
    let host_ws = format!("ssh://{}{}", host.machine, remote_ws.display());
    let remote_bin = root.join("bin");
    write_fake_ls(&remote_bin.join("fake-ls"));

    // Start without a remote host attached so the first open enters Error.
    let seen = Recorder::default();
    let installer = Installer::new(root.join("local-lsp"), String::new());
    let registry = Registry::new(&REMOTE_RECIPES, installer, String::new(), Box::new(seen.clone()));

    let uri = tempest_lsp::document_uri(&format!("{host_ws}/a.fake"));
    assert!(registry.did_open(&host_ws, &uri, "fake", 1, "after reconnect\n"));
    seen.wait_for("initial error before host connects", |seen| {
        seen.states.iter().find(|s| s.status == Status::Error).cloned()
    });

    // Attach the remote host (as herdr-core reconnect does) and restart errored entries.
    let remote = Arc::new(
        HcRemoteHost::new(host.client.clone())
            .with_extra_path(remote_bin.to_string_lossy().into_owned()),
    );
    registry.set_remote_host(Some(remote));
    registry.restart_errored_remote();

    let ready = seen.wait_for("recovered ready state", |seen| {
        seen.states.iter().find(|s| s.status == Status::Ready && s.pid.is_some()).cloned()
    });
    assert_eq!(ready.workspace_path, host_ws);
    let (_, diag_uri, diags) =
        seen.wait_for("replayed diagnostics", |seen| seen.diagnostics.first().cloned());
    assert_eq!(diag_uri, uri);
    assert_eq!(diags, json!([{ "message": "seen after reconnect\n" }]));

    registry.stop_all_and_wait();
}
