use std::io::Cursor;

use serde_json::Value;
use tempest_claude_cloud::fake::FakeAnthropicServer;
use tempest_control::cli::{Io, run_with_all};
use tempest_control::schedule::{NoopNotifier, ScheduleEnv};
use tempest_control::types::ControlError;
use tempest_core::config::Paths;
use tempest_core::schedule::NoopScheduler;

fn run_cloud(
    server: &FakeAnthropicServer,
    args: &[&str],
    stdin_text: &str,
) -> (i32, String, String) {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path());
    let backend = NoopScheduler::default();
    let notifier = NoopNotifier;
    let env = ScheduleEnv {
        paths: &paths,
        backend: &backend,
        tempest_binary: None,
        hc_session_override: None,
        connect_session: None,
        notifier: &notifier,
        on_host: false,
        cwd: "",
    };
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut stdin = Cursor::new(stdin_text.as_bytes());
    let mut io = Io { out: &mut out, err: &mut err, stdin: &mut stdin };
    let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let mut connect =
        || Err(ControlError::new(500, "internal", "hc should not be needed for cloud commands"));
    let code = run_with_all(&owned, &mut io, &env, &mut connect, None, Some(server.client()));
    (code, String::from_utf8_lossy(&out).into_owned(), String::from_utf8_lossy(&err).into_owned())
}

#[test]
fn cloud_cli_lists_shows_creates_sends_approves_interrupts_and_archives() {
    let server = FakeAnthropicServer::start();

    let (code, out, err) = run_cloud(&server, &["cloud", "status", "--json"], "");
    assert_eq!(code, 0, "{err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["status"]["claudeCodeConnected"], true);
    assert_eq!(v["status"]["managedAgentsConnected"], true);

    let (code, out, err) = run_cloud(&server, &["cloud", "list", "--json"], "");
    assert_eq!(code, 0, "{err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["sessions"].as_array().unwrap().len(), 2);

    let (code, out, err) = run_cloud(&server, &["cloud", "show", "sesn_01managed", "--json"], "");
    assert_eq!(code, 0, "{err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["pendingApprovals"].as_array().unwrap().len(), 1);
    assert_eq!(v["pendingApprovals"][0]["toolUseId"], "sevt_2");

    let (code, _, err) =
        run_cloud(&server, &["cloud", "approve", "sesn_01managed", "sevt_2", "--json"], "");
    assert_eq!(code, 0, "{err}");

    let (code, _, err) = run_cloud(&server, &["cloud", "interrupt", "sesn_01managed"], "");
    assert_eq!(code, 0, "{err}");

    let (code, out, err) = run_cloud(
        &server,
        &[
            "cloud",
            "create",
            "--source",
            "cloud",
            "--title",
            "CLI Created",
            "--repo",
            "https://github.com/acme/tempest",
            "--branch",
            "main",
            "--prompt",
            "Run clippy and fix warnings",
            "--json",
        ],
        "",
    );
    assert_eq!(code, 0, "{err}");
    let created: Value = serde_json::from_str(&out).unwrap();
    let created_id = created["session"]["id"].as_str().unwrap().to_owned();
    assert_eq!(created["session"]["title"], "CLI Created");

    let (code, _, err) =
        run_cloud(&server, &["cloud", "send", &created_id, "--stdin"], "Follow-up from stdin");
    assert_eq!(code, 0, "{err}");

    let (code, out, err) = run_cloud(&server, &["cloud", "events", &created_id], "");
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Follow-up from stdin"), "{out}");

    let (code, _, err) = run_cloud(&server, &["cloud", "archive", &created_id, "--json"], "");
    assert_eq!(code, 0, "{err}");

    let (code, out, err) = run_cloud(&server, &["cloud", "agents", "--json"], "");
    assert_eq!(code, 0, "{err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["agents"][0]["id"], "agent_01builder");

    let (code, out, err) = run_cloud(&server, &["cloud", "environments", "--json"], "");
    assert_eq!(code, 0, "{err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["environments"].as_array().unwrap().len(), 2);

    // Managed create forwards --repo, --branch, and --model, and returns Running post-prompt.
    let (code, out, err) = run_cloud(
        &server,
        &[
            "cloud",
            "create",
            "--source",
            "managed",
            "--title",
            "Release Audit",
            "--repo",
            "https://github.com/acme/tempest",
            "--branch",
            "release",
            "--model",
            "claude-opus-4-6",
            "--prompt",
            "Audit release",
            "--json",
        ],
        "",
    );
    assert_eq!(code, 0, "{err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["session"]["status"], "running");
    assert_eq!(v["session"]["branch"], "release");
    assert_eq!(v["session"]["model"], "claude-opus-4-6");
}

#[test]
fn cloud_cli_fails_when_requested_backend_errors() {
    use std::sync::Arc;
    use tempest_claude_cloud::CloudClient;
    use tempest_claude_cloud::credentials::{MemoryApiKeyStore, StaticOAuthProvider};

    let server = FakeAnthropicServer::start();
    let bad_client = CloudClient::with_parts(
        server.endpoints(),
        Arc::new(server),
        Arc::new(MemoryApiKeyStore::with_key("sk-ant-invalid")),
        Arc::new(StaticOAuthProvider::default()),
    );
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path());
    let backend = NoopScheduler::default();
    let notifier = NoopNotifier;
    let env = ScheduleEnv {
        paths: &paths,
        backend: &backend,
        tempest_binary: None,
        hc_session_override: None,
        connect_session: None,
        notifier: &notifier,
        on_host: false,
        cwd: "",
    };
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut stdin = Cursor::new(&b""[..]);
    let mut io = Io { out: &mut out, err: &mut err, stdin: &mut stdin };
    let owned: Vec<String> =
        ["cloud", "list", "--source", "managed", "--json"].into_iter().map(str::to_owned).collect();
    let mut connect = || Err(ControlError::new(500, "internal", "unused"));
    let code = run_with_all(&owned, &mut io, &env, &mut connect, None, Some(bad_client.clone()));
    assert_ne!(code, 0);
    let parsed: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(parsed["ok"], false);

    // `cloud environments` also fails when the only configured backend fails.
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut stdin = Cursor::new(&b""[..]);
    let mut io = Io { out: &mut out, err: &mut err, stdin: &mut stdin };
    let owned: Vec<String> =
        ["cloud", "environments", "--json"].into_iter().map(str::to_owned).collect();
    let code = run_with_all(&owned, &mut io, &env, &mut connect, None, Some(bad_client));
    assert_ne!(code, 0);
}
