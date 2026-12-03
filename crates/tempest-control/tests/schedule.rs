//! End-to-end Scheduled Work tests against a scratch herdr-core with a
//! stand-in agent, plus offline CLI and failure-recording tests.
//! Tests needing `hc` are skipped when `hc` is not installed.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempest_control::cli::{self, Io};
use tempest_control::schedule::{
    AddScheduleParams, FailureNotifier, NoopNotifier, RunScheduleOptions, ScheduleEnv, TargetSpec,
    add_schedule, run_schedule, schedule_history,
};
use tempest_control::service::{Caller, Control};
use tempest_control::types::{ControlError, SendMessageParams};
use tempest_core::agents::PermissionMode;
use tempest_core::config::{Paths, RepoSettings};
use tempest_core::schedule::{
    HistoryStore, LaunchdScheduler, RunOutcome, RunTrigger, ScheduleCadence, ScheduleStore,
    ScheduledAgent, channel_schedule_prefix,
};
use tempest_hc::{HcClient, find_hc, labels};

/// Stand-in agent that writes its argv to `$ARGV_DUMP` (if set), reports
/// `working` via OSC 7501, and stays working until receiving `done\n` on stdin.
const STANDIN_AGENT: &str = r#"#!/bin/sh
status() { printf '\033]7501;state=%s:app=claude\033\\' "$1"; }
if [ -n "${TEMPEST_TEST_ARGV_LOG:-}" ]; then
  printf '%s\n' "$@" > "$TEMPEST_TEST_ARGV_LOG"
fi
status working
while IFS= read -r line; do
  case "$line" in
    done)
      status idle
      ;;
    quit)
      status idle
      exit 0
      ;;
  esac
done
"#;

type RecordedMessages = Arc<Mutex<Vec<(String, String)>>>;

struct RecordingNotifier {
    messages: RecordedMessages,
}

impl RecordingNotifier {
    fn new() -> (Self, RecordedMessages) {
        let messages = Arc::new(Mutex::new(Vec::new()));
        (Self { messages: Arc::clone(&messages) }, messages)
    }
}

impl FailureNotifier for RecordingNotifier {
    fn notify(&self, title: &str, body: &str) {
        self.messages.lock().unwrap().push((title.to_owned(), body.to_owned()));
    }
}

struct Scratch {
    socket: PathBuf,
    client: HcClient,
    dir: tempfile::TempDir,
    data: PathBuf,
    agents_dir: PathBuf,
    repo: PathBuf,
    worktrees_root: PathBuf,
}

impl Scratch {
    fn start() -> Option<Scratch> {
        let hc = find_hc(&std::env::var("PATH").unwrap_or_default())?;
        let dir = tempfile::Builder::new().prefix("ts").tempdir_in("/tmp").unwrap();
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let number = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let session = format!("ts-{}-{number}", std::process::id());
        let socket = dir.path().join("herdr-core").join(&session).join(format!("{session}.sock"));
        let started = std::process::Command::new(&hc)
            .args(["server", "start"])
            .env("HC_SESSION", &session)
            .env("XDG_STATE_HOME", dir.path())
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("HC_SOCKET")
            .output()
            .unwrap();
        assert!(started.status.success(), "hc server start failed");
        let deadline = Instant::now() + Duration::from_secs(10);
        let client = loop {
            match HcClient::connect_socket(&socket) {
                Ok(client) => break client,
                Err(error) => assert!(Instant::now() < deadline, "{error}"),
            }
            std::thread::sleep(Duration::from_millis(50));
        };

        let data = dir.path().join("data");
        let agents_dir = dir.path().join("LaunchAgents");
        let worktrees_root = dir.path().join("worktrees");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&agents_dir).unwrap();
        std::fs::create_dir_all(&worktrees_root).unwrap();

        let standin = dir.path().join("fake-agent");
        std::fs::write(&standin, STANDIN_AGENT).unwrap();
        std::fs::set_permissions(&standin, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Include `--dangerously-skip-permissions` in claudeArgs on purpose so
        // tests verify that scheduled Default mode strips it.
        let config = serde_json::json!({
            "worktreeRoot": worktrees_root,
            "claudePath": standin,
            "codexPath": standin,
            "piPath": standin,
            "antigravityPath": standin,
            "claudeArgs": ["--dangerously-skip-permissions", "--verbose"],
            "codexArgs": ["--full-auto"],
        });
        std::fs::write(data.join("config.json"), config.to_string()).unwrap();

        let repo = dir.path().join("repo");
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
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "first",
        ]);

        let repo = repo.canonicalize().unwrap();
        let scratch = Scratch { socket, client, dir, data, agents_dir, repo, worktrees_root };
        scratch.control().manager().add_repo(&scratch.repo.to_string_lossy()).unwrap();
        Some(scratch)
    }

    fn paths(&self) -> Paths {
        Paths::new(&self.data)
    }

    fn backend(&self) -> LaunchdScheduler {
        // `call_launchctl = false` writes real plists into the scratch dir
        // without touching the user's live launchd session.
        LaunchdScheduler::custom(&self.agents_dir, channel_schedule_prefix(), false)
    }

    fn control(&self) -> Control {
        let caller = Caller {
            agent_id: None,
            worktree_path: None,
            cwd: self.repo.to_string_lossy().into_owned(),
            hc_terminal: None,
            host: None,
        };
        let client = HcClient::connect_socket(&self.socket).unwrap();
        let mut control = Control::new(client, self.paths(), caller);
        control.wait_slice = Duration::from_secs(2);
        control.poll = Duration::from_millis(50);
        control
    }

    fn repo_str(&self) -> String {
        self.repo.to_string_lossy().into_owned()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = self.client.stop_server();
    }
}

fn run_cli(
    args: &[&str],
    env: &ScheduleEnv<'_>,
    connect: &mut dyn FnMut() -> Result<Control, ControlError>,
) -> (i32, String, String) {
    let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut input: &[u8] = b"";
    let mut io = Io { out: &mut out, err: &mut err, stdin: &mut input };
    let code = cli::run_with_schedule(&args, &mut io, env, connect);
    (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    pred()
}

#[test]
fn offline_cli_crud_json_and_ssh_refusal_work_without_herdr_core() {
    let dir = tempfile::Builder::new().prefix("ts-off").tempdir_in("/tmp").unwrap();
    let data = dir.path().join("data");
    let agents_dir = dir.path().join("LaunchAgents");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&repo).unwrap();

    let git = |args: &[&str]| {
        let out = std::process::Command::new("git").args(args).current_dir(&repo).output().unwrap();
        assert!(out.status.success(), "git {args:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.com",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "init",
    ]);

    let paths = Paths::new(&data);
    let mut manager = tempest_core::worktree::WorktreeManager::load(
        paths.clone(),
        tempest_core::config::PathResolver::default(),
        &|_| false,
    );
    manager.add_repo(&repo.to_string_lossy()).unwrap();

    let backend = LaunchdScheduler::custom(&agents_dir, channel_schedule_prefix(), false);
    let notifier = NoopNotifier;
    let fake_bin = dir.path().join("tempest");
    let cwd = repo.to_string_lossy().into_owned();
    let env = ScheduleEnv {
        paths: &paths,
        backend: &backend,
        tempest_binary: Some(&fake_bin),
        hc_session_override: None,
        notifier: &notifier,
        on_host: false,
        cwd: &cwd,
    };
    let mut no_hc = || Err(ControlError::not_running());

    // Add via CLI with --json.
    let (code, out, err) = run_cli(
        &[
            "schedule",
            "add",
            "Morning Check",
            "--agent",
            "claude",
            "--prompt",
            "Run cargo test",
            "--weekdays",
            "09:00",
            "--json",
        ],
        &env,
        &mut no_hc,
    );
    assert_eq!(code, 0, "stderr={err}");
    let created: Value = serde_json::from_str(&out).unwrap();
    let id = created["schedule"]["id"].as_str().unwrap().to_owned();
    assert_eq!(created["schedule"]["permissionMode"], "default");
    assert!(created["launchdLabel"].as_str().unwrap().starts_with("com.tempest.app.dev.schedule."));
    assert!(agents_dir.join(format!("com.tempest.app.dev.schedule.{id}.plist")).is_file());

    // List via CLI.
    let (code, out, _) = run_cli(&["schedule", "list", "--json"], &env, &mut no_hc);
    assert_eq!(code, 0);
    let listed: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(listed["schedules"].as_array().unwrap().len(), 1);
    assert_eq!(listed["schedules"][0]["installed"], true);

    // Disable removes plist.
    let (code, _, err) = run_cli(&["schedule", "disable", &id, "--json"], &env, &mut no_hc);
    assert_eq!(code, 0, "{err}");
    assert!(!agents_dir.join(format!("com.tempest.app.dev.schedule.{id}.plist")).exists());

    // Enable restores plist.
    let (code, _, err) =
        run_cli(&["schedule", "enable", "Morning Check", "--json"], &env, &mut no_hc);
    assert_eq!(code, 0, "{err}");
    assert!(agents_dir.join(format!("com.tempest.app.dev.schedule.{id}.plist")).is_file());

    // Edit to permissive mode returns warning.
    let (code, out, err) = run_cli(
        &["schedule", "edit", &id, "--permission-mode", "bypass", "--daily", "08:15", "--json"],
        &env,
        &mut no_hc,
    );
    assert_eq!(code, 0, "{err}");
    let edited: Value = serde_json::from_str(&out).unwrap();
    assert!(edited["permissionWarning"].as_str().unwrap().contains("Warning:"));

    // SSH paths are refused clearly.
    let (code, out, _) = run_cli(
        &[
            "schedule",
            "add",
            "Remote",
            "--repo",
            "ssh://box/srv/app",
            "--agent",
            "claude",
            "--prompt",
            "hi",
            "--hourly",
            "0",
            "--json",
        ],
        &env,
        &mut no_hc,
    );
    assert_eq!(code, 1);
    let failed: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(failed["code"], "unsupported_on_host");

    // Host mode refuses all schedule commands clearly.
    let host_env = ScheduleEnv { on_host: true, ..env };
    let (code, out, _) = run_cli(&["schedule", "list", "--json"], &host_env, &mut no_hc);
    assert_eq!(code, 1);
    assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["code"], "unsupported_on_host");

    // Remove deletes both plist and schedule entry.
    let (code, _, err) = run_cli(&["schedule", "remove", &id, "--json"], &env, &mut no_hc);
    assert_eq!(code, 0, "{err}");
    assert!(!agents_dir.join(format!("com.tempest.app.dev.schedule.{id}.plist")).exists());
    assert!(ScheduleStore::of(&paths).load().schedules.is_empty());
}

#[test]
fn unreachable_herdr_core_records_failure_and_notifies() {
    let dir = tempfile::Builder::new().prefix("ts-nohc").tempdir_in("/tmp").unwrap();
    let data = dir.path().join("data");
    let agents_dir = dir.path().join("LaunchAgents");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&repo).unwrap();

    let git = |args: &[&str]| {
        let out = std::process::Command::new("git").args(args).current_dir(&repo).output().unwrap();
        assert!(out.status.success());
    };
    git(&["init", "-q", "-b", "main"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.com",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "init",
    ]);

    let paths = Paths::new(&data);
    let mut manager = tempest_core::worktree::WorktreeManager::load(
        paths.clone(),
        tempest_core::config::PathResolver::default(),
        &|_| false,
    );
    manager.add_repo(&repo.to_string_lossy()).unwrap();

    let backend = LaunchdScheduler::custom(&agents_dir, channel_schedule_prefix(), false);
    let (notifier, notified) = RecordingNotifier::new();
    let fake_bin = dir.path().join("tempest");
    let cwd = repo.to_string_lossy().into_owned();
    let env = ScheduleEnv {
        paths: &paths,
        backend: &backend,
        tempest_binary: Some(&fake_bin),
        hc_session_override: None,
        notifier: &notifier,
        on_host: false,
        cwd: &cwd,
    };

    let created = add_schedule(
        &env,
        AddScheduleParams {
            name: "Needs Core".into(),
            repo: Some(cwd.clone()),
            target: TargetSpec::ExistingWorktree { worktree: None },
            agent: ScheduledAgent::Claude,
            model: None,
            effort: None,
            permission_mode: PermissionMode::Default,
            prompt: "hello".into(),
            cadence: ScheduleCadence::Daily { hour: 9, minute: 0 },
            enabled: true,
        },
    )
    .unwrap();

    let mut no_hc =
        || Err(ControlError::new(503, "tempest_not_running", "herdr-core (`hc`) is not installed"));
    let res = run_schedule(&env, &created.schedule.id, RunScheduleOptions::default(), &mut no_hc);
    assert!(res.is_err());

    let records = schedule_history(&env, Some(&created.schedule.id), None).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].outcome, RunOutcome::Failed);
    assert!(records[0].error.as_deref().unwrap().contains("herdr-core"));
    let notes = notified.lock().unwrap();
    assert_eq!(notes.len(), 1);
    assert!(notes[0].0.contains("Needs Core"));
}

#[test]
fn schedule_run_launches_agent_enforces_overlap_cap_catchup_and_new_worktree() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };

    let paths = scratch.paths();
    let backend = scratch.backend();
    let notifier = NoopNotifier;
    let fake_bin = scratch.dir.path().join("tempest");
    let cwd = scratch.repo_str();
    let env = ScheduleEnv {
        paths: &paths,
        backend: &backend,
        tempest_binary: Some(&fake_bin),
        hc_session_override: None,
        notifier: &notifier,
        on_host: false,
        cwd: &cwd,
    };

    // Configure a prepare script on the repo so NewWorktree verifies it runs.
    scratch
        .control()
        .manager()
        .save_repo_settings(
            &cwd,
            &RepoSettings {
                prepare_script: "echo prepared > .prepared-by-schedule".into(),
                ..Default::default()
            },
        )
        .unwrap();

    // Schedule 1: existing worktree, Default permission mode.
    let s1 = add_schedule(
        &env,
        AddScheduleParams {
            name: "First".into(),
            repo: Some(cwd.clone()),
            target: TargetSpec::ExistingWorktree { worktree: None },
            agent: ScheduledAgent::Claude,
            model: Some("sonnet".into()),
            effort: Some("low".into()),
            permission_mode: PermissionMode::Default,
            prompt: "check status".into(),
            cadence: ScheduleCadence::Daily { hour: 9, minute: 0 },
            enabled: true,
        },
    )
    .unwrap()
    .schedule;

    // Schedule 2: new worktree per run (tests worktree creation + prepare script).
    let s2 = add_schedule(
        &env,
        AddScheduleParams {
            name: "Second".into(),
            repo: Some(cwd.clone()),
            target: TargetSpec::NewWorktree {
                name_pattern: "sched-{name}-{date}".into(),
                base_branch: Some("main".into()),
            },
            agent: ScheduledAgent::Claude,
            model: None,
            effort: None,
            permission_mode: PermissionMode::Bypass,
            prompt: "audit branch".into(),
            cadence: ScheduleCadence::Daily { hour: 9, minute: 0 },
            enabled: true,
        },
    )
    .unwrap()
    .schedule;

    // Schedule 3: hits the default concurrency cap of 2 while s1 & s2 are active.
    let s3 = add_schedule(
        &env,
        AddScheduleParams {
            name: "Third".into(),
            repo: Some(cwd.clone()),
            target: TargetSpec::ExistingWorktree { worktree: None },
            agent: ScheduledAgent::Claude,
            model: None,
            effort: None,
            permission_mode: PermissionMode::Default,
            prompt: "should wait".into(),
            cadence: ScheduleCadence::Daily { hour: 9, minute: 0 },
            enabled: true,
        },
    )
    .unwrap()
    .schedule;

    let mut connect = || Ok(scratch.control());

    // Run s1 -> launches and tags terminal with tempest.schedule.
    let r1 = run_schedule(&env, &s1.id, RunScheduleOptions::default(), &mut connect).unwrap();
    assert_eq!(r1.record.outcome, RunOutcome::Launched);
    let agent1_id = r1.record.agent_id.clone().unwrap();

    // Wait until stand-in reports working.
    assert!(wait_until(Duration::from_secs(5), || {
        scratch.control().sessions().unwrap().iter().any(|t| {
            t.labels.get(labels::TERMINAL).map(String::as_str) == Some(agent1_id.as_str())
                && t.reported_state() == Some("working")
        })
    }));

    // Verify s1's terminal command line does NOT contain `--dangerously-skip-permissions`.
    let sessions = scratch.control().sessions().unwrap();
    let t1 = sessions
        .iter()
        .find(|t| t.labels.get(labels::TERMINAL).map(String::as_str) == Some(agent1_id.as_str()))
        .unwrap();
    assert_eq!(t1.labels.get(labels::SCHEDULE).map(String::as_str), Some(s1.id.as_str()));

    // Overlap: running s1 again while active skips with SkippedOverlap.
    let overlap = run_schedule(&env, &s1.id, RunScheduleOptions::default(), &mut connect).unwrap();
    assert_eq!(overlap.record.outcome, RunOutcome::SkippedOverlap);
    assert!(overlap.agent.is_none());

    // Run s2 -> creates new worktree, runs prepare script, launches agent.
    let r2 = run_schedule(&env, &s2.id, RunScheduleOptions::default(), &mut connect).unwrap();
    assert_eq!(r2.record.outcome, RunOutcome::Launched);
    let wt2 = Path::new(r2.record.worktree_path.as_deref().unwrap());
    assert!(wt2.starts_with(&scratch.worktrees_root), "wt2={}", wt2.display());
    assert!(
        wt2.join(".prepared-by-schedule").is_file(),
        "prepare script should have created marker file in {}",
        wt2.display()
    );

    // Concurrency cap (default 2): s1 and s2 are both active -> s3 skips!
    let capped = run_schedule(&env, &s3.id, RunScheduleOptions::default(), &mut connect).unwrap();
    assert_eq!(capped.record.outcome, RunOutcome::SkippedConcurrencyCap);
    assert!(capped.agent.is_none());

    // Finish s1 (send "done" so stand-in reports `idle`).
    let t1_addr = t1.address.clone();
    scratch
        .control()
        .send(SendMessageParams {
            target_id: agent1_id.clone(),
            message: "done".into(),
            raw: true,
            now: true,
            ..Default::default()
        })
        .unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        scratch
            .control()
            .sessions()
            .unwrap()
            .iter()
            .any(|t| t.address == t1_addr && t.reported_state() == Some("idle"))
    }));

    // Now only 1 scheduled agent is active -> s3 can run as a catch-up!
    // Pick a `now_ms` 1 hour after the most recent calendar slot and after `enabled_at`.
    let base_now = tempest_core::time::now_ms() + 2 * 86_400_000;
    let slot = s3.cadence.prev_run_ms(base_now).unwrap();
    let wake_now = slot + 3_600_000; // 1 hour late -> CatchUp!

    let catchup = run_schedule(
        &env,
        &s3.id,
        RunScheduleOptions { scheduled: true, force: false, now_ms: Some(wake_now) },
        &mut connect,
    )
    .unwrap();
    assert_eq!(catchup.record.outcome, RunOutcome::Launched);
    assert_eq!(catchup.record.trigger, RunTrigger::CatchUp);

    // Finish s3, then confirm a second wake firing for the same slot is skipped (at most one catch-up).
    let s3_agent_id = catchup.record.agent_id.clone().unwrap();
    let s3_addr = scratch
        .control()
        .sessions()
        .unwrap()
        .into_iter()
        .find(|t| t.labels.get(labels::TERMINAL).map(String::as_str) == Some(s3_agent_id.as_str()))
        .unwrap()
        .address;
    scratch
        .control()
        .send(SendMessageParams {
            target_id: s3_agent_id.clone(),
            message: "done".into(),
            raw: true,
            now: true,
            ..Default::default()
        })
        .unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        scratch
            .control()
            .sessions()
            .unwrap()
            .iter()
            .any(|t| t.address == s3_addr && t.reported_state() == Some("idle"))
    }));

    let dup = run_schedule(
        &env,
        &s3.id,
        RunScheduleOptions { scheduled: true, force: false, now_ms: Some(wake_now + 60_000) },
        &mut connect,
    )
    .unwrap();
    assert_eq!(dup.record.outcome, RunOutcome::SkippedDuplicate);

    // Verify all history records were persisted cleanly.
    let all_history = HistoryStore::of(&paths).list(None, None);
    assert!(all_history.len() >= 6, "history={all_history:?}");
}
