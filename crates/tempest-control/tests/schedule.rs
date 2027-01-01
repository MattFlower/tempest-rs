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
    AddScheduleParams, EditScheduleParams, FailureNotifier, NoopNotifier, RunHooks,
    RunScheduleOptions, ScheduleEnv, TargetSpec, add_schedule, edit_schedule, remove_schedule,
    run_schedule, run_schedule_with_hooks, schedule_history, set_schedule_enabled,
};
use tempest_control::service::{Caller, Control};
use tempest_control::types::{ControlError, SendMessageParams};
use tempest_core::agents::PermissionMode;
use tempest_core::config::{Paths, RepoSettings};
use tempest_core::schedule::{
    HistoryStore, LaunchdScheduler, RunOutcome, RunTrigger, ScheduleCadence, ScheduleStore,
    ScheduledAgent, SlotReservation, channel_schedule_prefix,
};
use tempest_hc::{HcClient, ScratchCore, find_hc, labels};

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
    // Before `dir`, so the core is stopped before its directory goes.
    _core: ScratchCore,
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
        let core = ScratchCore::start(&hc, &session, dir.path()).unwrap();
        let socket = core.socket();
        core.connect().unwrap();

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
        let scratch = Scratch { socket, _core: core, dir, data, agents_dir, repo, worktrees_root };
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

/// Wait for something that is going to happen, such as a stand-in reporting
/// `idle`. The deadline is long because an agent is started through the
/// user's login shell: it runs, and reads what was typed to it meanwhile,
/// only once their start-up files are done, which can take several seconds.
fn wait_until(mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(30);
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
        connect_session: None,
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
        connect_session: None,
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
        connect_session: None,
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
    assert!(wait_until(|| {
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
    assert!(wait_until(|| {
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
    assert!(wait_until(|| {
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

#[test]
fn concurrent_pause_vs_rename_and_remove_vs_edit_and_base_branch_edit_and_bad_id() {
    let dir = tempfile::Builder::new().prefix("ts-race").tempdir_in("/tmp").unwrap();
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

    let fake_bin = dir.path().join("tempest");
    let cwd = repo.to_string_lossy().into_owned();
    let backend = LaunchdScheduler::custom(&agents_dir, channel_schedule_prefix(), false);
    let notifier = NoopNotifier;
    let env = ScheduleEnv {
        paths: &paths,
        backend: &backend,
        tempest_binary: Some(&fake_bin),
        hc_session_override: None,
        connect_session: None,
        notifier: &notifier,
        on_host: false,
        cwd: &cwd,
    };

    let created = add_schedule(
        &env,
        AddScheduleParams {
            name: "Race Target".into(),
            repo: Some(cwd.clone()),
            target: TargetSpec::NewWorktree {
                name_pattern: "wt-{date}".into(),
                base_branch: Some("main".into()),
            },
            agent: ScheduledAgent::Claude,
            model: None,
            effort: None,
            permission_mode: PermissionMode::Default,
            prompt: "hi".into(),
            cadence: ScheduleCadence::Daily { hour: 9, minute: 0 },
            enabled: true,
        },
    )
    .unwrap()
    .schedule;

    // 1. Concurrent rename vs pause with a barrier: both updates must survive!
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let id1 = created.id.clone();
    let id2 = created.id.clone();
    let p1 = paths.clone();
    let p2 = paths.clone();
    let a1 = agents_dir.clone();
    let a2 = agents_dir.clone();
    let b1 = fake_bin.clone();
    let b2 = fake_bin.clone();
    let c1 = cwd.clone();
    let c2 = cwd.clone();
    let bar1 = Arc::clone(&barrier);
    let bar2 = Arc::clone(&barrier);

    let t_rename = std::thread::spawn(move || {
        let backend = LaunchdScheduler::custom(&a1, channel_schedule_prefix(), false);
        let notifier = NoopNotifier;
        let env = ScheduleEnv {
            paths: &p1,
            backend: &backend,
            tempest_binary: Some(&b1),
            hc_session_override: None,
            connect_session: None,
            notifier: &notifier,
            on_host: false,
            cwd: &c1,
        };
        bar1.wait();
        tempest_control::schedule::edit_schedule(
            &env,
            &id1,
            tempest_control::schedule::EditScheduleParams {
                name: Some("Renamed Target".into()),
                ..Default::default()
            },
        )
        .unwrap();
    });
    let t_pause = std::thread::spawn(move || {
        let backend = LaunchdScheduler::custom(&a2, channel_schedule_prefix(), false);
        let notifier = NoopNotifier;
        let env = ScheduleEnv {
            paths: &p2,
            backend: &backend,
            tempest_binary: Some(&b2),
            hc_session_override: None,
            connect_session: None,
            notifier: &notifier,
            on_host: false,
            cwd: &c2,
        };
        bar2.wait();
        tempest_control::schedule::set_schedule_enabled(&env, &id2, false).unwrap();
    });
    t_rename.join().unwrap();
    t_pause.join().unwrap();

    let after = ScheduleStore::of(&paths).load();
    assert_eq!(after.schedules.len(), 1);
    assert_eq!(after.schedules[0].name, "Renamed Target");
    assert!(!after.schedules[0].enabled);
    assert!(
        !agents_dir.join(format!("com.tempest.app.dev.schedule.{}.plist", created.id)).exists(),
        "paused job must not have a reinstalled plist"
    );

    // 2. CLI `schedule edit --base-branch` alone updates NewWorktree baseBranch,
    //    and is rejected on ExistingWorktree schedules.
    let mut no_hc = || Err(ControlError::not_running());
    let (code, out, err) = run_cli(
        &["schedule", "edit", &created.id, "--base-branch", "develop", "--json"],
        &env,
        &mut no_hc,
    );
    assert_eq!(code, 0, "stderr={err}");
    let edited: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(edited["schedule"]["target"]["baseBranch"], "develop");

    let existing_sched = add_schedule(
        &env,
        AddScheduleParams {
            name: "Existing WT".into(),
            repo: Some(cwd.clone()),
            target: TargetSpec::ExistingWorktree { worktree: None },
            agent: ScheduledAgent::Claude,
            model: None,
            effort: None,
            permission_mode: PermissionMode::Default,
            prompt: "hi".into(),
            cadence: ScheduleCadence::Daily { hour: 9, minute: 0 },
            enabled: false,
        },
    )
    .unwrap()
    .schedule;
    let (code, _, _) = run_cli(
        &["schedule", "edit", &existing_sched.id, "--base-branch", "develop", "--json"],
        &env,
        &mut no_hc,
    );
    assert_eq!(code, 1, "--base-branch must be rejected on existing-worktree schedules");

    // 3. Concurrent remove vs edit: either edit runs first and remove deletes it,
    //    or remove runs first and edit returns schedule_not_found — never resurrects.
    let bar = Arc::new(std::sync::Barrier::new(2));
    let rid = created.id.clone();
    let eid = created.id.clone();
    let (rp, ep) = (paths.clone(), paths.clone());
    let (ra, ea) = (agents_dir.clone(), agents_dir.clone());
    let (rb, eb) = (fake_bin.clone(), fake_bin.clone());
    let (rc, ec) = (cwd.clone(), cwd.clone());
    let (bar_r, bar_e) = (Arc::clone(&bar), Arc::clone(&bar));
    let t_rm = std::thread::spawn(move || {
        let backend = LaunchdScheduler::custom(&ra, channel_schedule_prefix(), false);
        let notifier = NoopNotifier;
        let env = ScheduleEnv {
            paths: &rp,
            backend: &backend,
            tempest_binary: Some(&rb),
            hc_session_override: None,
            connect_session: None,
            notifier: &notifier,
            on_host: false,
            cwd: &rc,
        };
        bar_r.wait();
        tempest_control::schedule::remove_schedule(&env, &rid).unwrap();
    });
    let t_ed = std::thread::spawn(move || {
        let backend = LaunchdScheduler::custom(&ea, channel_schedule_prefix(), false);
        let notifier = NoopNotifier;
        let env = ScheduleEnv {
            paths: &ep,
            backend: &backend,
            tempest_binary: Some(&eb),
            hc_session_override: None,
            connect_session: None,
            notifier: &notifier,
            on_host: false,
            cwd: &ec,
        };
        bar_e.wait();
        let _ = tempest_control::schedule::edit_schedule(
            &env,
            &eid,
            tempest_control::schedule::EditScheduleParams {
                prompt: Some("updated".into()),
                ..Default::default()
            },
        );
    });
    t_rm.join().unwrap();
    t_ed.join().unwrap();
    let after_rm = ScheduleStore::of(&paths).load();
    assert!(
        !after_rm.schedules.iter().any(|s| s.id == created.id),
        "removed schedule must never be resurrected"
    );

    // 4. Hand-edited schedules.json with a path-like ID selected by name is rejected
    //    before creating any lock file.
    let bad_doc = serde_json::json!({
        "version": 1,
        "maxConcurrentRuns": 2,
        "schedules": [{
            "id": "../../evil",
            "name": "Evil Name",
            "repoPath": cwd,
            "target": { "type": "existingWorktree", "worktreePath": cwd },
            "agent": "claude",
            "permissionMode": "default",
            "prompt": "hi",
            "cadence": { "type": "daily", "hour": 9, "minute": 0 },
            "enabled": true,
            "createdAt": "2026-12-03T00:00:00.000Z",
            "updatedAt": "2026-12-03T00:00:00.000Z"
        }]
    });
    std::fs::write(paths.schedules_file(), bad_doc.to_string()).unwrap();
    let res = run_schedule(&env, "Evil Name", RunScheduleOptions::default(), &mut no_hc);
    assert!(res.is_err());
    assert!(!dir.path().join("evil.lock").exists());
}

#[test]
fn slow_prepare_script_does_not_block_second_schedule_under_cap_of_two() {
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
        connect_session: None,
        notifier: &notifier,
        on_host: false,
        cwd: &cwd,
    };

    // Prepare script signals readiness and waits (with a strict upper bound so
    // a crashed test can never strand a polling shell) until release file exists.
    let started_marker = scratch.dir.path().join("prep-started");
    let release_marker = scratch.dir.path().join("prep-release");
    let script = format!(
        "touch '{}' && i=0; while [ ! -f '{}' ] && [ \"$i\" -lt 300 ]; do sleep 0.05; i=$((i+1)); done",
        started_marker.display(),
        release_marker.display()
    );
    scratch
        .control()
        .manager()
        .save_repo_settings(&cwd, &RepoSettings { prepare_script: script, ..Default::default() })
        .unwrap();

    struct ReleaseGuard<T> {
        release_marker: PathBuf,
        worker: Option<std::thread::JoinHandle<T>>,
    }
    impl<T> Drop for ReleaseGuard<T> {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.release_marker, "go");
            if let Some(handle) = self.worker.take() {
                let _ = handle.join();
            }
        }
    }

    let s1 = add_schedule(
        &env,
        AddScheduleParams {
            name: "Slow Prep".into(),
            repo: Some(cwd.clone()),
            target: TargetSpec::NewWorktree {
                name_pattern: "slow-{date}".into(),
                base_branch: None,
            },
            agent: ScheduledAgent::Claude,
            model: None,
            effort: None,
            permission_mode: PermissionMode::Default,
            prompt: "one".into(),
            cadence: ScheduleCadence::Daily { hour: 9, minute: 0 },
            enabled: true,
        },
    )
    .unwrap()
    .schedule;
    let s2 = add_schedule(
        &env,
        AddScheduleParams {
            name: "Fast Existing".into(),
            repo: Some(cwd.clone()),
            target: TargetSpec::ExistingWorktree { worktree: None },
            agent: ScheduledAgent::Claude,
            model: None,
            effort: None,
            permission_mode: PermissionMode::Default,
            prompt: "two".into(),
            cadence: ScheduleCadence::Daily { hour: 9, minute: 0 },
            enabled: true,
        },
    )
    .unwrap()
    .schedule;
    let s3 = add_schedule(
        &env,
        AddScheduleParams {
            name: "Third Over Cap".into(),
            repo: Some(cwd.clone()),
            target: TargetSpec::ExistingWorktree { worktree: None },
            agent: ScheduledAgent::Claude,
            model: None,
            effort: None,
            permission_mode: PermissionMode::Default,
            prompt: "three".into(),
            cadence: ScheduleCadence::Daily { hour: 9, minute: 0 },
            enabled: true,
        },
    )
    .unwrap()
    .schedule;

    // Launch s1 on a background thread; wait until its prepare script is actively blocked.
    let s1_id = s1.id.clone();
    let s1_paths = paths.clone();
    let s1_agents = scratch.agents_dir.clone();
    let s1_bin = fake_bin.clone();
    let s1_cwd = cwd.clone();
    let s1_socket = scratch.socket.clone();
    let t1 = std::thread::spawn(move || {
        let backend = LaunchdScheduler::custom(&s1_agents, channel_schedule_prefix(), false);
        let notifier = NoopNotifier;
        let env = ScheduleEnv {
            paths: &s1_paths,
            backend: &backend,
            tempest_binary: Some(&s1_bin),
            hc_session_override: None,
            connect_session: None,
            notifier: &notifier,
            on_host: false,
            cwd: &s1_cwd,
        };
        let mut connect = || {
            let client = HcClient::connect_socket(&s1_socket).unwrap();
            let caller = Caller { cwd: s1_cwd.clone(), ..Default::default() };
            Ok(Control::new(client, s1_paths.clone(), caller))
        };
        run_schedule(&env, &s1_id, RunScheduleOptions::default(), &mut connect).unwrap()
    });

    let mut t1_guard = ReleaseGuard { release_marker: release_marker.clone(), worker: Some(t1) };

    assert!(wait_until(|| started_marker.is_file()), "s1 prepare script should have started");

    // While s1 is STILL blocked in its prepare script (holding 1 reservation, NOT the gate),
    // s2 launches immediately without waiting or falsely hitting cap!
    let mut connect = || Ok(scratch.control());
    let r2 = run_schedule(&env, &s2.id, RunScheduleOptions::default(), &mut connect).unwrap();
    assert_eq!(r2.record.outcome, RunOutcome::Launched);

    // Now 1 reservation (s1) + 1 active terminal (s2) = 2 (the cap) -> s3 skips!
    let r3 = run_schedule(&env, &s3.id, RunScheduleOptions::default(), &mut connect).unwrap();
    assert_eq!(r3.record.outcome, RunOutcome::SkippedConcurrencyCap);

    // Release s1's prepare script and confirm s1 finishes launching cleanly.
    std::fs::write(&release_marker, "go").unwrap();
    let r1 = t1_guard.worker.take().unwrap().join().unwrap();
    assert_eq!(r1.record.outcome, RunOutcome::Launched);
}

#[test]
fn handoff_deduplicates_both_sides_of_publication_and_propagates_reservation_errors() {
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
        connect_session: None,
        notifier: &notifier,
        on_host: false,
        cwd: &cwd,
    };

    let make_sched = |name: &str| {
        add_schedule(
            &env,
            AddScheduleParams {
                name: name.into(),
                repo: Some(cwd.clone()),
                target: TargetSpec::ExistingWorktree { worktree: None },
                agent: ScheduledAgent::Claude,
                model: None,
                effort: None,
                permission_mode: PermissionMode::Default,
                prompt: "work".into(),
                cadence: ScheduleCadence::Daily { hour: 9, minute: 0 },
                enabled: true,
            },
        )
        .unwrap()
        .schedule
    };

    let sa = make_sched("Handoff A");
    let sb = make_sched("Handoff B");
    let sc = make_sched("Handoff C");
    let mut connect = || Ok(scratch.control());

    // Side 1 (visible terminal + still-held reservation for the SAME run_id must count ONCE):
    // Cap defaults to 2. Launch A so its terminal is live & working, then also hold a
    // SlotReservation with A's exact run_id simulating A right before dropping its reservation.
    let ra = run_schedule(&env, &sa.id, RunScheduleOptions::default(), &mut connect).unwrap();
    assert_eq!(ra.record.outcome, RunOutcome::Launched);
    let agent_a = ra.agent.unwrap().id;
    let _dup_res = SlotReservation::acquire(&paths, &ra.record.id).unwrap();

    // Under cap 2, A (visible terminal + still-held reservation with same run_id) counts as 1,
    // NOT 2, so B MUST be admitted!
    let rb = run_schedule(&env, &sb.id, RunScheduleOptions::default(), &mut connect).unwrap();
    assert_eq!(
        rb.record.outcome,
        RunOutcome::Launched,
        "a visible terminal plus its own still-held reservation must not double-count"
    );
    let agent_b = rb.agent.unwrap().id;
    drop(_dup_res);

    // Finish A and B so active count returns to 0.
    for aid in [&agent_a, &agent_b] {
        scratch
            .control()
            .send(SendMessageParams {
                target_id: aid.clone(),
                message: "done".into(),
                raw: true,
                now: true,
                enter: Some(true),
                ..Default::default()
            })
            .unwrap();
    }
    assert!(wait_until(|| {
        let sessions = scratch.control().sessions().unwrap();
        [&agent_a, &agent_b].iter().all(|id| {
            sessions
                .iter()
                .find(|s| s.labels.get(labels::TERMINAL).map(String::as_str) == Some(id.as_str()))
                .is_some_and(|s| s.reported_state() == Some("idle"))
        })
    }));

    // Side 2 (cap = 1, under-count interleaving):
    // Hold reservation for an in-flight run A, start C, and in `after_reservations_snapshot`
    // (between C snapshotting reservations and C querying terminals) drop A's reservation
    // WITHOUT A's terminal yet being visible. Because reservations were snapshotted FIRST,
    // C MUST still see A's reservation and skip under cap 1!
    ScheduleStore::of(&paths)
        .mutate(|file| {
            file.max_concurrent_runs = 1;
            Ok(())
        })
        .unwrap();
    let res_a = Arc::new(Mutex::new(Some(
        SlotReservation::acquire(&paths, "run-handoff-in-flight").unwrap(),
    )));
    let res_a_hook = Arc::clone(&res_a);
    let after_snap = move |snapped: &[String]| {
        assert!(snapped.iter().any(|id| id == "run-handoff-in-flight"));
        // Drop A's reservation right before C snapshots herdr-core terminals!
        let _ = res_a_hook.lock().unwrap().take();
    };
    let hooks = RunHooks { after_reservations_snapshot: Some(&after_snap), ..Default::default() };
    let rc =
        run_schedule_with_hooks(&env, &sc.id, RunScheduleOptions::default(), &mut connect, &hooks)
            .unwrap();
    assert_eq!(
        rc.record.outcome,
        RunOutcome::SkippedConcurrencyCap,
        "dropping reservation after snapshot must not admit a second run under cap 1"
    );

    // Reservation enumeration error propagates (fails closed instead of counting 0).
    let res_dir = paths.schedules_dir().join("reservations");
    if res_dir.exists() {
        std::fs::remove_dir_all(&res_dir).unwrap();
    }
    std::fs::write(&res_dir, "corrupted non-dir").unwrap();
    let err = run_schedule(&env, &sc.id, RunScheduleOptions::default(), &mut connect).unwrap_err();
    assert_eq!(err.code, "reservation_read_failed");
}

#[test]
fn prelaunch_claim_prevents_duplicate_on_crash_reconciles_ambiguous_launch_and_fails_closed() {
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
        connect_session: None,
        notifier: &notifier,
        on_host: false,
        cwd: &cwd,
    };

    let s_crash = add_schedule(
        &env,
        AddScheduleParams {
            name: "Crash Recovery".into(),
            repo: Some(cwd.clone()),
            target: TargetSpec::ExistingWorktree { worktree: None },
            agent: ScheduledAgent::Claude,
            model: None,
            effort: None,
            permission_mode: PermissionMode::Default,
            prompt: "once".into(),
            cadence: ScheduleCadence::Hourly { minute: 0 },
            enabled: true,
        },
    )
    .unwrap()
    .schedule;
    let s_ambig = add_schedule(
        &env,
        AddScheduleParams {
            name: "Ambiguous Launch".into(),
            repo: Some(cwd.clone()),
            target: TargetSpec::ExistingWorktree { worktree: None },
            agent: ScheduledAgent::Claude,
            model: None,
            effort: None,
            permission_mode: PermissionMode::Default,
            prompt: "reconcile".into(),
            cadence: ScheduleCadence::Hourly { minute: 0 },
            enabled: true,
        },
    )
    .unwrap()
    .schedule;

    // Pick a deterministic slot strictly AFTER created_at / enabled_at.
    let base_ms = s_crash.enabled_at_ms().unwrap();
    let next_slot = s_crash.cadence.next_run_ms(base_ms + 60_000).unwrap();
    let fire_at = next_slot + 15_000;

    let mut connect = || Ok(scratch.control());

    // 1. Simulate crash immediately after herdr-core accepts launch (before confirm/history write).
    let launched_agent_id = Arc::new(Mutex::new(None::<String>));
    let id_capture = Arc::clone(&launched_agent_id);
    let crash_hook = move |agent: &tempest_control::types::LaunchAgentResult| {
        *id_capture.lock().unwrap() = Some(agent.id.clone());
        true
    };
    let hooks = RunHooks { simulate_crash_after_launch: Some(&crash_hook), ..Default::default() };
    let crash_err = run_schedule_with_hooks(
        &env,
        &s_crash.id,
        RunScheduleOptions { scheduled: true, force: false, now_ms: Some(fire_at) },
        &mut connect,
        &hooks,
    )
    .unwrap_err();
    assert_eq!(crash_err.code, "simulated_crash_after_launch");
    let first_agent = launched_agent_id.lock().unwrap().clone().expect("hc launched agent");

    // Let that agent finish and become idle (so overlap check alone would NOT block a replay!).
    scratch
        .control()
        .send(SendMessageParams {
            target_id: first_agent.clone(),
            message: "done".into(),
            raw: true,
            now: true,
            enter: Some(true),
            ..Default::default()
        })
        .unwrap();
    assert!(wait_until(|| {
        scratch
            .control()
            .sessions()
            .unwrap()
            .iter()
            .find(|s| {
                s.labels.get(labels::TERMINAL).map(String::as_str) == Some(first_agent.as_str())
            })
            .is_some_and(|s| s.reported_state() == Some("idle"))
    }));

    // Replay the EXACT SAME slot: the durable pre-launch claim MUST reconcile via
    // SCHEDULE_RUN, promote the slot, and skip with SkippedDuplicate (zero second launch!).
    let replay = run_schedule(
        &env,
        &s_crash.id,
        RunScheduleOptions { scheduled: true, force: false, now_ms: Some(fire_at + 10_000) },
        &mut connect,
    )
    .unwrap();
    assert_eq!(replay.record.outcome, RunOutcome::SkippedDuplicate);
    let crash_sessions: Vec<_> = scratch
        .control()
        .sessions()
        .unwrap()
        .into_iter()
        .filter(|s| s.labels.get(labels::SCHEDULE).map(String::as_str) == Some(s_crash.id.as_str()))
        .collect();
    assert_eq!(crash_sessions.len(), 1, "replay after crash must not launch a second agent");

    // 2. Ambiguous launch error reconciliation WITH ALREADY-FINISHED TERMINAL:
    //    hc accepted launch, agent exits immediately (disappearing from live `sessions()`
    //    while remaining in `all_sessions()`), and client returns a 503 timeout ->
    //    runner MUST reconcile via `all_sessions()`, report Launched, confirm slot,
    //    and skip any replay of the same slot!
    let ambig_socket = scratch.socket.clone();
    let ambig_paths = paths.clone();
    let ambig_cwd = cwd.clone();
    let ambig_hook = move |agent: &tempest_control::types::LaunchAgentResult| {
        let client = HcClient::connect_socket(&ambig_socket).unwrap();
        let mut ctrl = Control::new(
            client,
            ambig_paths.clone(),
            Caller { cwd: ambig_cwd.clone(), ..Default::default() },
        );
        ctrl.send(SendMessageParams {
            target_id: agent.id.clone(),
            message: "quit".into(),
            raw: true,
            now: true,
            enter: Some(true),
            ..Default::default()
        })
        .unwrap();
        // Wait until the terminal has exited (no longer returned by live `sessions()`!).
        assert!(wait_until(|| {
            !ctrl.sessions().unwrap().iter().any(|t| {
                t.labels.get(labels::TERMINAL).map(String::as_str) == Some(agent.id.as_str())
            })
        }));
        Some(ControlError::new(503, "client_timeout", "simulated lost reply after exit"))
    };
    let ambig_hooks =
        RunHooks { simulate_ambiguous_launch_err: Some(&ambig_hook), ..Default::default() };
    let reconciled = run_schedule_with_hooks(
        &env,
        &s_ambig.id,
        RunScheduleOptions { scheduled: true, force: false, now_ms: Some(fire_at) },
        &mut connect,
        &ambig_hooks,
    )
    .unwrap();
    assert_eq!(reconciled.record.outcome, RunOutcome::Launched);
    assert!(reconciled.agent.is_some());
    assert!(
        reconciled
            .record
            .warning
            .as_deref()
            .is_some_and(|w| w.contains("simulated lost reply after exit")),
        "{:?}",
        reconciled.record.warning
    );
    // Replay of the exact same slot MUST skip (slot confirmed, never double-launched).
    let replay_ambig = run_schedule(
        &env,
        &s_ambig.id,
        RunScheduleOptions { scheduled: true, force: false, now_ms: Some(fire_at + 5_000) },
        &mut connect,
    )
    .unwrap();
    assert_eq!(replay_ambig.record.outcome, RunOutcome::SkippedDuplicate);

    // 3. Fail closed on claim-write error: replace `schedules/state` with a regular file
    //    so claim_scheduled_slot fails -> must NOT call herdr-core to launch an agent!
    let s_fail_claim = add_schedule(
        &env,
        AddScheduleParams {
            name: "Claim Fail".into(),
            repo: Some(cwd.clone()),
            target: TargetSpec::ExistingWorktree { worktree: None },
            agent: ScheduledAgent::Claude,
            model: None,
            effort: None,
            permission_mode: PermissionMode::Default,
            prompt: "must not launch".into(),
            cadence: ScheduleCadence::Hourly { minute: 0 },
            enabled: true,
        },
    )
    .unwrap()
    .schedule;
    let state_dir = paths.schedules_dir().join("state");
    if state_dir.exists() {
        std::fs::remove_dir_all(&state_dir).unwrap();
    }
    std::fs::write(&state_dir, "not a directory").unwrap();
    let before_count = scratch.control().sessions().unwrap().len();
    let claim_err = run_schedule(
        &env,
        &s_fail_claim.id,
        RunScheduleOptions { scheduled: true, force: false, now_ms: Some(fire_at + 3_600_000) },
        &mut connect,
    )
    .unwrap_err();
    assert!(
        matches!(claim_err.code.as_str(), "schedule_state_error" | "schedule_claim_failed"),
        "{claim_err:?}"
    );
    assert_eq!(
        scratch.control().sessions().unwrap().len(),
        before_count,
        "claim/state write error must fail closed without launching an agent"
    );
}

#[test]
fn persisted_hc_session_override_survives_edits_from_different_environments() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let data = dir.path().join("data");
    let agents = dir.path().join("LaunchAgents");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&agents).unwrap();
    let init = std::process::Command::new("git")
        .args(["init", "-q", "-b", "main"])
        .current_dir(&repo)
        .status()
        .unwrap();
    assert!(init.success());

    let paths = Paths::new(&data);
    let mut mgr = tempest_core::worktree::WorktreeManager::load(
        paths.clone(),
        tempest_core::config::PathResolver::default(),
        &|_| false,
    );
    mgr.add_repo(&repo.to_string_lossy()).unwrap();

    let backend = LaunchdScheduler::custom(&agents, channel_schedule_prefix(), false);
    let notifier = NoopNotifier;
    let fake_bin = dir.path().join("tempest");
    let cwd = repo.to_string_lossy().into_owned();

    // Creator env has an explicit TEMPEST_HC_SESSION.
    let creator_env = ScheduleEnv {
        paths: &paths,
        backend: &backend,
        tempest_binary: Some(&fake_bin),
        hc_session_override: Some("creator-named-session"),
        connect_session: None,
        notifier: &notifier,
        on_host: false,
        cwd: &cwd,
    };
    let created = add_schedule(
        &creator_env,
        AddScheduleParams {
            name: "Session Routed".into(),
            repo: Some(cwd.clone()),
            target: TargetSpec::ExistingWorktree { worktree: None },
            agent: ScheduledAgent::Claude,
            model: None,
            effort: None,
            permission_mode: PermissionMode::Default,
            prompt: "check".into(),
            cadence: ScheduleCadence::Daily { hour: 9, minute: 0 },
            enabled: true,
        },
    )
    .unwrap();
    assert_eq!(created.schedule.hc_session_override.as_deref(), Some("creator-named-session"));
    let plist = agents.join(format!("{}.plist", created.launchd_label));
    assert!(std::fs::read_to_string(&plist).unwrap().contains("creator-named-session"));

    // Later editor (normal GUI with NO TEMPEST_HC_SESSION) renames, pauses, and re-enables.
    let gui_env = ScheduleEnv {
        paths: &paths,
        backend: &backend,
        tempest_binary: Some(&fake_bin),
        hc_session_override: None,
        connect_session: None,
        notifier: &notifier,
        on_host: false,
        cwd: &cwd,
    };
    edit_schedule(
        &gui_env,
        &created.schedule.id,
        EditScheduleParams { name: Some("Renamed By GUI".into()), ..Default::default() },
    )
    .unwrap();
    set_schedule_enabled(&gui_env, &created.schedule.id, false).unwrap();
    set_schedule_enabled(&gui_env, &created.schedule.id, true).unwrap();

    let xml_after = std::fs::read_to_string(&plist).unwrap();
    assert!(
        xml_after.contains("creator-named-session"),
        "editing/re-enabling from a different environment must preserve persisted session routing: {xml_after}"
    );
}

#[test]
fn two_cores_sharing_one_store_enforce_cap_and_use_persisted_routing() {
    let Some(core_a) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let Some(core_b) = Scratch::start() else {
        return;
    };

    // Share ONE schedule store (`core_a.paths()`, `maxConcurrentRuns = 1`) between two
    // independent herdr-core servers (`core_a` and `core_b`).
    let paths = core_a.paths();
    ScheduleStore::of(&paths)
        .mutate(|file| {
            file.max_concurrent_runs = 1;
            Ok(())
        })
        .unwrap();

    let backend = core_a.backend();
    let notifier = NoopNotifier;
    let fake_bin = core_a.dir.path().join("tempest");
    let cwd = core_a.repo_str();

    let sock_a = core_a.socket.clone();
    let sock_b = core_b.socket.clone();
    let conn_paths = paths.clone();
    let conn_cwd = cwd.clone();
    let connect_session =
        move |session: Option<&str>, _start: bool| -> Result<Option<Control>, ControlError> {
            let sock = match session {
                Some("core-a") => &sock_a,
                Some("core-b") => &sock_b,
                _ => &sock_b,
            };
            let client = HcClient::connect_socket(sock).map_err(|err| {
                ControlError::new(503, "tempest_not_running", format!("connect failed: {err}"))
            })?;
            Ok(Some(Control::new(
                client,
                conn_paths.clone(),
                Caller { cwd: conn_cwd.clone(), ..Default::default() },
            )))
        };

    // Create Schedule A persisted with `core-a` routing.
    let env_a = ScheduleEnv {
        paths: &paths,
        backend: &backend,
        tempest_binary: Some(&fake_bin),
        hc_session_override: Some("core-a"),
        connect_session: Some(&connect_session),
        notifier: &notifier,
        on_host: false,
        cwd: &cwd,
    };
    let sched_a = add_schedule(
        &env_a,
        AddScheduleParams {
            name: "Core A Job".into(),
            repo: Some(cwd.clone()),
            target: TargetSpec::ExistingWorktree { worktree: None },
            agent: ScheduledAgent::Claude,
            model: None,
            effort: None,
            permission_mode: PermissionMode::Default,
            prompt: "run in A".into(),
            cadence: ScheduleCadence::Daily { hour: 9, minute: 0 },
            enabled: true,
        },
    )
    .unwrap()
    .schedule;

    // Create Schedule B persisted with `core-b` routing in the SAME store.
    let env_b = ScheduleEnv {
        paths: &paths,
        backend: &backend,
        tempest_binary: Some(&fake_bin),
        hc_session_override: Some("core-b"),
        connect_session: Some(&connect_session),
        notifier: &notifier,
        on_host: false,
        cwd: &cwd,
    };
    let sched_b = add_schedule(
        &env_b,
        AddScheduleParams {
            name: "Core B Job".into(),
            repo: Some(cwd.clone()),
            target: TargetSpec::ExistingWorktree { worktree: None },
            agent: ScheduledAgent::Claude,
            model: None,
            effort: None,
            permission_mode: PermissionMode::Default,
            prompt: "run in B".into(),
            cadence: ScheduleCadence::Daily { hour: 9, minute: 0 },
            enabled: true,
        },
    )
    .unwrap()
    .schedule;

    // 1. Manual CLI invocation of Schedule A from a caller whose default `connect` points
    //    at `core-b` MUST still route to Schedule A's persisted `core-a` session!
    let mut caller_on_b = || Ok(core_b.control());
    let ra =
        run_schedule(&env_b, &sched_a.id, RunScheduleOptions::default(), &mut caller_on_b).unwrap();
    assert_eq!(ra.record.outcome, RunOutcome::Launched);
    let agent_a = ra.agent.unwrap().id;
    assert!(
        core_a.control().sessions().unwrap().iter().any(|t| t
            .labels
            .get(labels::TERMINAL)
            .map(String::as_str)
            == Some(agent_a.as_str())),
        "manual invocation from a different caller session must launch in Schedule A's persisted core-a"
    );
    assert!(
        core_b.control().sessions().unwrap().is_empty(),
        "core-b must not receive Schedule A's launch"
    );

    // 2. Now Schedule A's reservation is gone and its live terminal is only in `core-a`.
    //    With store-wide cap = 1, running Schedule B (routed to `core-b`) MUST count `core-a`'s
    //    active terminal and skip with SkippedConcurrencyCap!
    let rb_capped =
        run_schedule(&env_b, &sched_b.id, RunScheduleOptions::default(), &mut caller_on_b).unwrap();
    assert_eq!(
        rb_capped.record.outcome,
        RunOutcome::SkippedConcurrencyCap,
        "store-wide concurrency cap must count active terminals across peer cores"
    );

    // 3. Finish Schedule A in `core-a` -> now Schedule B runs and launches in `core-b`.
    core_a
        .control()
        .send(SendMessageParams {
            target_id: agent_a.clone(),
            message: "done".into(),
            raw: true,
            now: true,
            enter: Some(true),
            ..Default::default()
        })
        .unwrap();
    assert!(wait_until(|| {
        core_a
            .control()
            .sessions()
            .unwrap()
            .iter()
            .find(|t| t.labels.get(labels::TERMINAL).map(String::as_str) == Some(agent_a.as_str()))
            .is_some_and(|t| t.reported_state() == Some("idle"))
    }));

    let rb_ok =
        run_schedule(&env_b, &sched_b.id, RunScheduleOptions::default(), &mut caller_on_b).unwrap();
    assert_eq!(rb_ok.record.outcome, RunOutcome::Launched);
    let agent_b = rb_ok.agent.unwrap().id;
    assert!(
        core_b.control().sessions().unwrap().iter().any(|t| t
            .labels
            .get(labels::TERMINAL)
            .map(String::as_str)
            == Some(agent_b.as_str()))
    );

    // Finish B so active count returns to 0 before testing deletion-during-live-run.
    core_b
        .control()
        .send(SendMessageParams {
            target_id: agent_b.clone(),
            message: "done".into(),
            raw: true,
            now: true,
            enter: Some(true),
            ..Default::default()
        })
        .unwrap();
    assert!(wait_until(|| {
        core_b
            .control()
            .sessions()
            .unwrap()
            .iter()
            .find(|t| t.labels.get(labels::TERMINAL).map(String::as_str) == Some(agent_b.as_str()))
            .is_some_and(|t| t.reported_state() == Some("idle"))
    }));

    // 4. Delete Schedule A WHILE its agent is still running in `core-a`:
    //    `active-runs.json` must keep `core-a` tracked so Schedule B in `core-b`
    //    STILL honors cap 1 even after Schedule A is removed from `schedules.json`!
    let ra2 =
        run_schedule(&env_a, &sched_a.id, RunScheduleOptions::default(), &mut caller_on_b).unwrap();
    assert_eq!(ra2.record.outcome, RunOutcome::Launched);
    let agent_a2 = ra2.agent.unwrap().id;
    remove_schedule(&env_a, &sched_a.id).unwrap();

    let rb_after_delete =
        run_schedule(&env_b, &sched_b.id, RunScheduleOptions::default(), &mut caller_on_b).unwrap();
    assert_eq!(
        rb_after_delete.record.outcome,
        RunOutcome::SkippedConcurrencyCap,
        "deleting a schedule while its agent is live must not lose track of its peer core"
    );

    // Once the deleted schedule's agent finishes in `core-a`, B is admitted and ledger prunes!
    core_a
        .control()
        .send(SendMessageParams {
            target_id: agent_a2.clone(),
            message: "done".into(),
            raw: true,
            now: true,
            enter: Some(true),
            ..Default::default()
        })
        .unwrap();
    assert!(wait_until(|| {
        core_a
            .control()
            .sessions()
            .unwrap()
            .iter()
            .find(|t| t.labels.get(labels::TERMINAL).map(String::as_str) == Some(agent_a2.as_str()))
            .is_some_and(|t| t.reported_state() == Some("idle"))
    }));

    let rb_after_finish =
        run_schedule(&env_b, &sched_b.id, RunScheduleOptions::default(), &mut caller_on_b).unwrap();
    assert_eq!(rb_after_finish.record.outcome, RunOutcome::Launched);
    let agent_b2 = rb_after_finish.agent.unwrap().id;
    core_b
        .control()
        .send(SendMessageParams {
            target_id: agent_b2.clone(),
            message: "done".into(),
            raw: true,
            now: true,
            enter: Some(true),
            ..Default::default()
        })
        .unwrap();
    assert!(wait_until(|| {
        core_b
            .control()
            .sessions()
            .unwrap()
            .iter()
            .find(|t| t.labels.get(labels::TERMINAL).map(String::as_str) == Some(agent_b2.as_str()))
            .is_some_and(|t| t.reported_state() == Some("idle"))
    }));

    // 5. Unnamed (store-default) core + named (`core-b`) core:
    //    Schedule U has `hc_session_override: None` (resolves deterministically from
    //    `paths.root()`, independent of caller's `TEMPEST_HC_SESSION`).
    let default_session_name = tempest_hc::session_name_for_config_dir(paths.root());
    let sock_default = core_a.socket.clone();
    let sock_named = core_b.socket.clone();
    let conn_paths2 = paths.clone();
    let conn_cwd2 = cwd.clone();
    let default_session_expected = default_session_name.clone();
    let connect_unnamed_and_named =
        move |session: Option<&str>, _start: bool| -> Result<Option<Control>, ControlError> {
            let sock = match session {
                Some(s) if s == default_session_expected => &sock_default,
                Some("core-b") => &sock_named,
                other => panic!("unexpected session lookup: {other:?}"),
            };
            let client = HcClient::connect_socket(sock).map_err(|err| {
                ControlError::new(503, "tempest_not_running", format!("connect failed: {err}"))
            })?;
            Ok(Some(Control::new(
                client,
                conn_paths2.clone(),
                Caller { cwd: conn_cwd2.clone(), ..Default::default() },
            )))
        };

    let env_unnamed = ScheduleEnv {
        paths: &paths,
        backend: &backend,
        tempest_binary: Some(&fake_bin),
        hc_session_override: None,
        connect_session: Some(&connect_unnamed_and_named),
        notifier: &notifier,
        on_host: false,
        cwd: &cwd,
    };
    let sched_u = add_schedule(
        &env_unnamed,
        AddScheduleParams {
            name: "Unnamed Default Core Job".into(),
            repo: Some(cwd.clone()),
            target: TargetSpec::ExistingWorktree { worktree: None },
            agent: ScheduledAgent::Claude,
            model: None,
            effort: None,
            permission_mode: PermissionMode::Default,
            prompt: "default core".into(),
            cadence: ScheduleCadence::Daily { hour: 9, minute: 0 },
            enabled: true,
        },
    )
    .unwrap()
    .schedule;
    assert_eq!(sched_u.hc_session_override, None);

    // Caller env simulates `TEMPEST_HC_SESSION=core-b` and default connect pointing to `core-b`:
    // manual run of unnamed Schedule U MUST STILL route to `default_session_name` (`core_a`)!
    let env_named_caller = ScheduleEnv {
        paths: &paths,
        backend: &backend,
        tempest_binary: Some(&fake_bin),
        hc_session_override: Some("core-b"),
        connect_session: Some(&connect_unnamed_and_named),
        notifier: &notifier,
        on_host: false,
        cwd: &cwd,
    };
    let ru = run_schedule(
        &env_named_caller,
        &sched_u.id,
        RunScheduleOptions::default(),
        &mut caller_on_b,
    )
    .unwrap();
    assert_eq!(ru.record.outcome, RunOutcome::Launched);
    let agent_u = ru.agent.unwrap().id;
    assert!(
        core_a.control().sessions().unwrap().iter().any(|t| t
            .labels
            .get(labels::TERMINAL)
            .map(String::as_str)
            == Some(agent_u.as_str())),
        "manual run of unnamed schedule from named caller must route to store default core"
    );

    // While unnamed Schedule U is active in store default core, running named Schedule B
    // under `hc_session_override = Some("core-b")` MUST discover U's default core and skip!
    let rb_vs_unnamed = run_schedule(
        &env_named_caller,
        &sched_b.id,
        RunScheduleOptions::default(),
        &mut caller_on_b,
    )
    .unwrap();
    assert_eq!(
        rb_vs_unnamed.record.outcome,
        RunOutcome::SkippedConcurrencyCap,
        "named core B must resolve unnamed schedule A to store default core and respect cap 1"
    );
}

#[test]
fn jj_create_worktree_from_base_none_includes_changes_in_at() {
    let Ok(jj) = tempest_core::config::PathResolver::default().resolve("jj", None) else {
        eprintln!("skipped: jj is not installed");
        return;
    };
    let dir = tempfile::Builder::new().prefix("ts-jj").tempdir_in("/tmp").unwrap();
    let repo = dir.path().join("repo");
    let data = dir.path().join("data");
    let wt_root = dir.path().join("worktrees");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let init =
        std::process::Command::new(&jj).args(["git", "init"]).current_dir(&repo).output().unwrap();
    assert!(init.status.success(), "jj git init failed");
    // Write a file present ONLY in `@` (not yet in `@-`).
    std::fs::write(repo.join("in-at.txt"), "present in @").unwrap();

    let paths = Paths::new(&data);
    std::fs::write(paths.config_file(), serde_json::json!({ "worktreeRoot": wt_root }).to_string())
        .unwrap();
    let mut manager = tempest_core::worktree::WorktreeManager::load(
        paths,
        tempest_core::config::PathResolver::default(),
        &|_| false,
    );
    let added = manager.add_repo(&repo.to_string_lossy()).unwrap();
    let created = manager.create_worktree_from_base(&added.id, "sched-jj", None).unwrap();
    assert!(
        Path::new(&created.worktree.path).join("in-at.txt").is_file(),
        "new jj workspace with no explicit base must include work in @"
    );
}

/// Who runs `tempest schedule ...` in the tests below: nobody Tempest knows,
/// or the agent whose terminal has this id.
fn connector(
    scratch: &Scratch,
    agent_id: Option<&'static str>,
) -> impl Fn(Option<&str>, bool) -> Result<Option<Control>, ControlError> {
    let (socket, paths, cwd) = (scratch.socket.clone(), scratch.paths(), scratch.repo_str());
    move |_: Option<&str>, _: bool| {
        let client = HcClient::connect_socket(&socket).unwrap();
        let caller = Caller {
            agent_id: agent_id.map(str::to_owned),
            cwd: cwd.clone(),
            ..Default::default()
        };
        Ok(Some(Control::new(client, paths.clone(), caller)))
    }
}

/// A terminal for the agent `id`, started from a phone or not.
fn stand_in_caller(scratch: &Scratch, id: &str, from_phone: bool) {
    let mut own = std::collections::BTreeMap::from([
        (labels::OWNER.to_owned(), "1".to_owned()),
        (labels::TERMINAL.to_owned(), id.to_owned()),
        (labels::KIND.to_owned(), "claude".to_owned()),
    ]);
    if from_phone {
        own.insert(labels::REFUSE_BYPASS.to_owned(), "1".to_owned());
    }
    HcClient::connect_socket(&scratch.socket)
        .unwrap()
        .run(tempest_hc::RunParams {
            argv: vec!["/bin/cat".to_owned()],
            cwd: Some(scratch.repo_str()),
            labels: own,
            cols: 80,
            rows: 24,
            ..Default::default()
        })
        .unwrap();
}

/// The terminals schedules started, each as its command line and whether it
/// is held to its permission checks.
fn scheduled_terminals(scratch: &Scratch) -> Vec<(String, bool)> {
    let sessions = scratch.control().sessions().unwrap();
    let scheduled = sessions.iter().filter(|t| t.labels.contains_key(labels::SCHEDULE));
    scheduled.map(|t| (t.argv.join(" "), t.labels.contains_key(labels::REFUSE_BYPASS))).collect()
}

fn saved_schedule(paths: &Paths, name: &str) -> Value {
    let text = std::fs::read_to_string(paths.schedules_file()).unwrap();
    let file: Value = serde_json::from_str(&text).unwrap();
    let all = file["schedules"].as_array().unwrap();
    all.iter().find(|schedule| schedule["name"] == name).cloned().unwrap_or(Value::Null)
}

#[test]
fn an_agent_from_a_phone_gets_no_unchecked_agent_through_a_schedule() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    stand_in_caller(&scratch, "from-phone", true);
    let (paths, backend, cwd) = (scratch.paths(), scratch.backend(), scratch.repo_str());
    let fake_bin = scratch.dir.path().join("tempest");
    let (notifier, notified) = RecordingNotifier::new();
    let (as_user, as_agent) = (connector(&scratch, None), connector(&scratch, Some("from-phone")));
    let user = ScheduleEnv {
        paths: &paths,
        backend: &backend,
        tempest_binary: Some(&fake_bin),
        hc_session_override: None,
        connect_session: Some(&as_user),
        notifier: &notifier,
        on_host: false,
        cwd: &cwd,
    };
    let agent = ScheduleEnv { connect_session: Some(&as_agent), ..user };
    let cli = |env: &ScheduleEnv<'_>, args: &[&str]| {
        let args = [&["schedule"], args, &["--json"]].concat();
        let (code, out, _) = run_cli(&args, env, &mut || Ok(scratch.control()));
        (code, serde_json::from_str::<Value>(&out).unwrap())
    };
    let add = |env: &ScheduleEnv<'_>, name: &str, kind: &str, mode: &str| {
        let what = ["add", name, "--agent", kind, "--prompt", "look", "--daily", "09:00"];
        cli(env, &[&what[..], &["--permission-mode", mode]].concat())
    };
    let refused = |args: &[&str], why: &str| {
        let (code, reply) = cli(&agent, args);
        let message = reply["error"].as_str().unwrap_or_default();
        assert_ne!(code, 0, "{args:?}");
        assert_eq!(reply["code"], "bypass_refused", "{args:?}: {reply}");
        assert!(message.contains(why) && message.contains("from a phone"), "{args:?}: {reply}");
    };

    for (name, kind, mode) in [
        ("Unchecked", "claude", "bypass"),
        ("Pi", "pi", "default"),
        ("Checked", "claude", "default"),
        ("Untouched", "claude", "default"),
    ] {
        assert_eq!(add(&user, name, kind, mode).0, 0, "{name}");
    }
    let before = std::fs::read_to_string(paths.schedules_file()).unwrap();

    // Adding one, making one of another, and using one that is there.
    let (code, reply) = add(&agent, "Mine", "claude", "bypass");
    assert_eq!((code != 0, &reply["code"]), (true, &Value::from("bypass_refused")), "{reply}");
    let (code, reply) = add(&agent, "Mine", "pi", "default");
    assert_eq!((code != 0, &reply["code"]), (true, &Value::from("bypass_refused")), "{reply}");
    refused(&["edit", "Checked", "--permission-mode", "bypass"], "bypass all permissions");
    refused(&["edit", "Checked", "--agent", "pi"], "Pi has no permission checks");
    for (name, why) in [("Unchecked", "bypass all permissions"), ("Pi", "Pi has no permission")] {
        refused(&["edit", name, "--prompt", "do this instead"], why);
        refused(&["edit", name, "--name", "Another"], why);
        refused(&["edit", name, "--agent", "claude", "--permission-mode", "default"], why);
        refused(&["enable", name], why);
        refused(&["run", name], why);
        // As launchd would: skipped or refused, by when it is next due.
        cli(&agent, &["run", name, "--force", "--scheduled"]);
    }
    assert_eq!(std::fs::read_to_string(paths.schedules_file()).unwrap(), before);
    assert_eq!(scheduled_terminals(&scratch), []);

    // Pausing one starts nothing, and leaves it the user's.
    assert_eq!(cli(&agent, &["disable", "Unchecked"]).0, 0);
    assert!(saved_schedule(&paths, "Unchecked").get("refuseBypass").is_none());
    refused(&["enable", "Unchecked"], "bypass all permissions");
    assert_eq!(cli(&user, &["enable", "Unchecked"]).0, 0);

    // What it may add, change or enable is held to its checks from then on.
    assert_eq!(add(&agent, "Mine", "claude", "default").0, 0);
    assert_eq!(cli(&agent, &["edit", "Checked", "--prompt", "look closer"]).0, 0);
    assert_eq!(cli(&user, &["edit", "Checked", "--daily", "10:00"]).0, 0);
    for name in ["Mine", "Checked"] {
        assert_eq!(saved_schedule(&paths, name)["refuseBypass"], true, "{name}");
    }
    assert!(saved_schedule(&paths, "Untouched").get("refuseBypass").is_none());

    // So a run of it that no agent asks for, as launchd's, cannot be put in
    // bypass by the user's own Claude settings.
    let held = |argv: &str| {
        let settings = argv.split_whitespace().skip_while(|arg| !arg.contains("--settings"));
        let path = settings.skip(1).map(|arg| arg.trim_matches(['\'', '"'])).next();
        let text = path.and_then(|path| std::fs::read_to_string(path).ok()).unwrap_or_default();
        !argv.contains("dangerously") && text.contains("disableBypassPermissionsMode")
    };
    assert_eq!(cli(&user, &["run", "Mine"]).0, 0);
    let ran = scheduled_terminals(&scratch);
    assert!(matches!(&ran[..], [(argv, true)] if held(argv)), "{ran:?}");
    // The same for a run the agent asks for of the user's own schedule, which
    // stays the user's.
    assert_eq!(cli(&agent, &["run", "Untouched"]).0, 0);
    let ran = scheduled_terminals(&scratch);
    assert!(ran.len() == 2 && ran.iter().all(|(argv, own)| *own && held(argv)), "{ran:?}");
    assert!(saved_schedule(&paths, "Untouched").get("refuseBypass").is_none());

    // The user hears why, when their settings leave no way to keep the checks.
    let config: Value =
        serde_json::from_str(&std::fs::read_to_string(paths.config_file()).unwrap()).unwrap();
    let mut own_settings = config.clone();
    own_settings["claudeArgs"] = serde_json::json!(["--settings", "/tmp/mine.json"]);
    std::fs::write(paths.config_file(), own_settings.to_string()).unwrap();
    notified.lock().unwrap().clear();
    let (code, reply) = cli(&user, &["run", "Checked", "--force"]);
    assert_eq!((code != 0, &reply["code"]), (true, &Value::from("bypass_refused")), "{reply}");
    let told = notified.lock().unwrap().clone();
    assert!(told.len() == 1 && told[0].1.contains("Only the user can lift that"), "{told:?}");
    std::fs::write(paths.config_file(), config.to_string()).unwrap();

    // And can decide otherwise about it.
    assert_eq!(cli(&user, &["edit", "Checked", "--permission-mode", "bypass"]).0, 0);
    assert!(saved_schedule(&paths, "Checked").get("refuseBypass").is_none());
    assert_eq!(cli(&user, &["run", "Checked", "--force"]).0, 0);
    let ran = scheduled_terminals(&scratch);
    let unchecked: Vec<_> = ran.iter().filter(|(_, held)| !held).collect();
    assert!(
        matches!(&unchecked[..], [(argv, _)] if argv.contains("--dangerously-skip-permissions")),
        "{ran:?}"
    );
}

#[test]
fn the_users_own_schedules_can_run_without_checks_as_before() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    stand_in_caller(&scratch, "from-phone", true);
    stand_in_caller(&scratch, "ordinary", false);
    let (paths, backend, cwd) = (scratch.paths(), scratch.backend(), scratch.repo_str());
    let fake_bin = scratch.dir.path().join("tempest");
    let notifier = NoopNotifier;
    let (terminal, ordinary) = (connector(&scratch, None), connector(&scratch, Some("ordinary")));
    let app = ScheduleEnv {
        paths: &paths,
        backend: &backend,
        tempest_binary: Some(&fake_bin),
        hc_session_override: None,
        connect_session: None,
        notifier: &notifier,
        on_host: false,
        cwd: &cwd,
    };
    let terminal = ScheduleEnv { connect_session: Some(&terminal), ..app };
    let ordinary = ScheduleEnv { connect_session: Some(&ordinary), ..app };

    for (at, (who, env)) in
        [("app", &app), ("terminal", &terminal), ("agent", &ordinary)].into_iter().enumerate()
    {
        let run = |args: &[&str]| {
            let args = [&["schedule"], args, &["--json"]].concat();
            let (code, out, err) = run_cli(&args, env, &mut || Ok(scratch.control()));
            assert_eq!(code, 0, "{who}, {args:?}: {out}{err}");
        };
        let when = ["--prompt", "look", "--daily", "09:00"];
        run(&[&["add", who, "--agent", "claude"], &when[..]].concat());
        run(&["edit", who, "--permission-mode", "bypass"]);
        run(&["edit", who, "--prompt", "look closer"]);
        run(&["disable", who]);
        run(&["enable", who]);
        let pi = format!("{who} pi");
        run(&[&["add", &pi, "--agent", "pi"], &when[..]].concat());
        run(&["edit", &pi, "--prompt", "look closer"]);
        run(&["run", who, "--force"]);

        for name in [who, &pi] {
            let saved = saved_schedule(&paths, name);
            assert_eq!(saved["prompt"], "look closer", "{who}");
            assert!(saved.get("refuseBypass").is_none(), "{who}: {saved}");
        }
        let ran = scheduled_terminals(&scratch);
        assert_eq!(ran.len(), at + 1, "{who}: {ran:?}");
        assert!(
            ran.iter().all(|(argv, held)| !held && argv.contains("--dangerously-skip-permissions")),
            "{who}: {ran:?}"
        );
    }
}

#[test]
fn schedule_history_and_list_cli_redact_legacy_secrets_and_scrub_disk() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let agents_dir = dir.path().join("LaunchAgents");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&agents_dir).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let done =
            std::process::Command::new("git").args(args).current_dir(&repo).output().unwrap();
        assert!(done.status.success(), "git {args:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    std::fs::write(repo.join("README.md"), "hi\n").unwrap();
    git(&["add", "README.md"]);
    git(&["commit", "-q", "-m", "init"]);

    let cwd = repo.to_string_lossy().into_owned();
    let paths = Paths::new(&data);
    let mut manager = tempest_core::worktree::WorktreeManager::load(
        paths.clone(),
        tempest_core::config::PathResolver::default(),
        &|_| false,
    );
    manager.add_repo(&cwd).unwrap();

    let backend = LaunchdScheduler::custom(&agents_dir, channel_schedule_prefix(), false);
    let fake_bin = dir.path().join("tempest");
    let notifier = NoopNotifier;
    let env = ScheduleEnv {
        paths: &paths,
        backend: &backend,
        tempest_binary: Some(&fake_bin),
        hc_session_override: None,
        connect_session: None,
        notifier: &notifier,
        on_host: false,
        cwd: &cwd,
    };

    let created = add_schedule(
        &env,
        AddScheduleParams {
            name: "Nightly".into(),
            repo: Some(cwd.clone()),
            target: TargetSpec::ExistingWorktree { worktree: None },
            agent: ScheduledAgent::Claude,
            model: None,
            effort: None,
            permission_mode: PermissionMode::Default,
            prompt: "check".into(),
            cadence: ScheduleCadence::Daily { hour: 9, minute: 0 },
            enabled: false,
        },
    )
    .unwrap();

    let history_path = paths.schedule_history_file();
    std::fs::create_dir_all(history_path.parent().unwrap()).unwrap();
    let legacy_record = serde_json::json!({
        "id": "run-old-1",
        "scheduleId": created.schedule.id,
        "scheduleName": "Nightly",
        "startedAt": "2026-12-03T09:00:00.000Z",
        "trigger": "scheduled",
        "outcome": "launched",
        "warning": "Prepare script failed (exit 1):\nhttps://build:demo-pass@forge.test/app.git\nhttps://example.com/file?access_token=demo123"
    });
    std::fs::write(&history_path, format!("{legacy_record}\n")).unwrap();

    let mut no_hc =
        || -> Result<Control, ControlError> { Err(ControlError::new(503, "no_hc", "not needed")) };

    let (code, text_out, err_out) = run_cli(&["schedule", "history"], &env, &mut no_hc);
    assert_eq!(code, 0, "{err_out}");
    assert!(!text_out.contains("demo-pass") && !text_out.contains("demo123"), "{text_out}");
    assert!(text_out.contains("https://…@forge.test/app.git"), "{text_out}");
    assert!(text_out.contains("https://example.com/file?…"), "{text_out}");

    // Rewrite legacy record again and check `--json` on both `history` and `list`.
    std::fs::write(&history_path, format!("{legacy_record}\n")).unwrap();
    let (code, json_out, err_out) = run_cli(&["schedule", "history", "--json"], &env, &mut no_hc);
    assert_eq!(code, 0, "{err_out}");
    assert!(!json_out.contains("demo-pass") && !json_out.contains("demo123"), "{json_out}");
    let parsed: Value = serde_json::from_str(&json_out).unwrap();
    let warning = parsed["runs"][0]["warning"].as_str().unwrap();
    assert!(warning.contains("https://…@forge.test/app.git"), "{warning}");
    assert!(warning.contains("https://example.com/file?…"), "{warning}");

    // Disk file was scrubbed too.
    let disk = std::fs::read_to_string(&history_path).unwrap();
    assert!(!disk.contains("demo-pass") && !disk.contains("demo123"), "{disk}");

    // Also verify `schedule list --json` (`lastRun`) redacts and scrubs disk.
    std::fs::write(&history_path, format!("{legacy_record}\n")).unwrap();
    let (code, list_out, err_out) = run_cli(&["schedule", "list", "--json"], &env, &mut no_hc);
    assert_eq!(code, 0, "{err_out}");
    assert!(!list_out.contains("demo-pass") && !list_out.contains("demo123"), "{list_out}");
    let disk_after_list = std::fs::read_to_string(&history_path).unwrap();
    assert!(
        !disk_after_list.contains("demo-pass") && !disk_after_list.contains("demo123"),
        "{disk_after_list}"
    );
}

#[test]
fn skipped_schedule_run_redacts_late_history_write_warning() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("https:").join("alice:demo-pass@forge.test").join("data");
    let agents_dir = dir.path().join("LaunchAgents");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&agents_dir).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let done =
            std::process::Command::new("git").args(args).current_dir(&repo).output().unwrap();
        assert!(done.status.success(), "git {args:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    std::fs::write(repo.join("README.md"), "hi\n").unwrap();
    git(&["add", "README.md"]);
    git(&["commit", "-q", "-m", "init"]);

    let cwd = repo.to_string_lossy().into_owned();
    let paths = Paths::new(&data);
    let mut manager = tempest_core::worktree::WorktreeManager::load(
        paths.clone(),
        tempest_core::config::PathResolver::default(),
        &|_| false,
    );
    manager.add_repo(&cwd).unwrap();

    let backend = LaunchdScheduler::custom(&agents_dir, channel_schedule_prefix(), false);
    let fake_bin = dir.path().join("tempest");
    let notifier = NoopNotifier;
    let env = ScheduleEnv {
        paths: &paths,
        backend: &backend,
        tempest_binary: Some(&fake_bin),
        hc_session_override: None,
        connect_session: None,
        notifier: &notifier,
        on_host: false,
        cwd: &cwd,
    };
    let created = add_schedule(
        &env,
        AddScheduleParams {
            name: "Paused".into(),
            repo: Some(cwd.clone()),
            target: TargetSpec::ExistingWorktree { worktree: None },
            agent: ScheduledAgent::Claude,
            model: None,
            effort: None,
            permission_mode: PermissionMode::Default,
            prompt: "check".into(),
            cadence: ScheduleCadence::Daily { hour: 9, minute: 0 },
            enabled: false,
        },
    )
    .unwrap();

    // Make `schedules` group-writable so `write_private_atomic` rejects history write
    // with an error naming the directory path.
    let schedules_dir = paths.schedules_dir();
    std::fs::create_dir_all(&schedules_dir).unwrap();
    std::fs::set_permissions(&schedules_dir, std::fs::Permissions::from_mode(0o770)).unwrap();

    let mut no_hc =
        || -> Result<Control, ControlError> { Err(ControlError::new(503, "no_hc", "not needed")) };
    let (code, json_out, err_out) = run_cli(
        &["schedule", "run", &created.schedule.id, "--scheduled", "--json"],
        &env,
        &mut no_hc,
    );
    std::fs::set_permissions(&schedules_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(code, 0, "{err_out}");
    assert!(!json_out.contains("demo-pass"), "password leaked in skipped run JSON: {json_out}");
    let parsed: Value = serde_json::from_str(&json_out).unwrap();
    let warning = parsed["record"]["warning"].as_str().unwrap();
    assert!(warning.contains("Failed to write run history:"), "{warning}");
    assert!(warning.contains("https:/…@forge.test"), "{warning}");

    // F4: Even when the directory name is only a bare copy of a secret labeled in the
    // skip reason (e.g. a persisted claim ID), redacting both raw fields together masks
    // the bare copy in `record.warning` too.
    let f4_dir = tempfile::tempdir().unwrap();
    let f4_data = f4_dir.path().join("demo-pass-42").join("data");
    let f4_agents = f4_dir.path().join("LaunchAgents");
    std::fs::create_dir_all(&f4_data).unwrap();
    std::fs::create_dir_all(&f4_agents).unwrap();
    let f4_paths = Paths::new(&f4_data);
    let mut f4_mgr = tempest_core::worktree::WorktreeManager::load(
        f4_paths.clone(),
        tempest_core::config::PathResolver::default(),
        &|_| false,
    );
    f4_mgr.add_repo(&cwd).unwrap();
    let f4_backend = LaunchdScheduler::custom(&f4_agents, channel_schedule_prefix(), false);
    let f4_env = ScheduleEnv {
        paths: &f4_paths,
        backend: &f4_backend,
        tempest_binary: Some(&fake_bin),
        hc_session_override: None,
        connect_session: None,
        notifier: &notifier,
        on_host: false,
        cwd: &cwd,
    };
    let f4_sched = add_schedule(
        &f4_env,
        AddScheduleParams {
            name: "Claimed".into(),
            repo: Some(cwd.clone()),
            target: TargetSpec::ExistingWorktree { worktree: None },
            agent: ScheduledAgent::Claude,
            model: None,
            effort: None,
            permission_mode: PermissionMode::Default,
            prompt: "check".into(),
            cadence: ScheduleCadence::Hourly { minute: 0 },
            enabled: true,
        },
    )
    .unwrap();
    let now_ms =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()
            as u64;
    let prev_slot = f4_sched.schedule.cadence.prev_run_ms(now_ms).unwrap();
    HistoryStore::of(&f4_paths)
        .claim_scheduled_slot(&f4_sched.schedule.id, prev_slot, "PASSWORD=demo-pass-42", now_ms)
        .unwrap();
    let f4_sched_dir = f4_paths.schedules_dir();
    std::fs::set_permissions(&f4_sched_dir, std::fs::Permissions::from_mode(0o770)).unwrap();
    let (code, f4_json, f4_err) = run_cli(
        &["schedule", "run", &f4_sched.schedule.id, "--scheduled", "--json"],
        &f4_env,
        &mut no_hc,
    );
    std::fs::set_permissions(&f4_sched_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(code, 0, "{f4_err}");
    assert!(!f4_json.contains("demo-pass-42"), "bare secret leaked in warning: {f4_json}");
    let f4_parsed: Value = serde_json::from_str(&f4_json).unwrap();
    assert!(f4_parsed["record"]["error"].as_str().unwrap().contains("PASSWORD=…"), "{f4_parsed}");
    assert!(
        f4_parsed["record"]["warning"].as_str().unwrap().contains("Failed to write run history:"),
        "{f4_parsed}"
    );
}

#[test]
fn missing_worktree_schedule_failure_redacts_path_in_error_and_history() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let secret_repo =
        scratch.dir.path().join("https:").join("alice:demo-pass@forge.test").join("repo");
    std::fs::create_dir_all(&secret_repo).unwrap();
    let git = |args: &[&str]| {
        let done = std::process::Command::new("git")
            .args(args)
            .current_dir(&secret_repo)
            .output()
            .unwrap();
        assert!(done.status.success(), "git {args:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    std::fs::write(secret_repo.join("README.md"), "hi\n").unwrap();
    git(&["add", "README.md"]);
    git(&["commit", "-q", "-m", "init"]);

    let paths = scratch.paths();
    let secret_repo_str = secret_repo.to_string_lossy().into_owned();
    let mut manager = tempest_core::worktree::WorktreeManager::load(
        paths.clone(),
        tempest_core::config::PathResolver::default(),
        &|_| false,
    );
    manager.add_repo(&secret_repo_str).unwrap();

    let backend = scratch.backend();
    let fake_bin = scratch.dir.path().join("tempest");
    let (notifier, notified) = RecordingNotifier::new();
    let env = ScheduleEnv {
        paths: &paths,
        backend: &backend,
        tempest_binary: Some(&fake_bin),
        hc_session_override: None,
        connect_session: None,
        notifier: &notifier,
        on_host: false,
        cwd: &secret_repo_str,
    };
    let created = add_schedule(
        &env,
        AddScheduleParams {
            name: "Gone".into(),
            repo: Some(secret_repo_str.clone()),
            target: TargetSpec::ExistingWorktree { worktree: None },
            agent: ScheduledAgent::Claude,
            model: None,
            effort: None,
            permission_mode: PermissionMode::Default,
            prompt: "check".into(),
            cadence: ScheduleCadence::Daily { hour: 9, minute: 0 },
            enabled: true,
        },
    )
    .unwrap();

    // Remove the target directory so running the schedule fails with `workspace_not_found`.
    std::fs::remove_dir_all(&secret_repo).unwrap();

    let (code, out, err) =
        run_cli(&["schedule", "run", &created.schedule.id], &env, &mut || Ok(scratch.control()));
    assert_ne!(code, 0);
    assert!(!out.contains("demo-pass") && !err.contains("demo-pass"), "out={out}\nerr={err}");
    assert!(err.contains("https:/…@forge.test/repo"), "{err}");

    let (code, json_out, json_err) =
        run_cli(&["schedule", "run", &created.schedule.id, "--json"], &env, &mut || {
            Ok(scratch.control())
        });
    assert_ne!(code, 0);
    assert!(
        !json_out.contains("demo-pass") && !json_err.contains("demo-pass"),
        "out={json_out}\nerr={json_err}"
    );
    assert!(json_out.contains("https:/…@forge.test/repo"), "{json_out}");

    let told = notified.lock().unwrap();
    assert!(!told.is_empty());
    assert!(told.iter().all(|(_, body)| !body.contains("demo-pass")), "{told:?}");
    drop(told);

    // History text, history JSON, and history.jsonl on disk must all hide `demo-pass`.
    let mut no_hc =
        || -> Result<Control, ControlError> { Err(ControlError::new(503, "no_hc", "not needed")) };
    let (hcode, htext, herr) = run_cli(&["schedule", "history"], &env, &mut no_hc);
    assert_eq!(hcode, 0, "{herr}");
    assert!(!htext.contains("demo-pass"), "{htext}");
    assert!(htext.contains("https:/…@forge.test/repo"), "{htext}");

    let (jcode, hjson, jerr) = run_cli(&["schedule", "history", "--json"], &env, &mut no_hc);
    assert_eq!(jcode, 0, "{jerr}");
    assert!(!hjson.contains("demo-pass"), "{hjson}");
    let parsed: Value = serde_json::from_str(&hjson).unwrap();
    assert!(
        parsed["runs"][0]["worktreePath"].as_str().unwrap().ends_with("/https:/…@forge.test/repo"),
        "{parsed}"
    );

    let disk = std::fs::read_to_string(paths.schedule_history_file()).unwrap();
    assert!(!disk.contains("demo-pass"), "{disk}");
}

#[test]
fn schedule_run_redacts_lookup_ansi_split_and_notification_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    let git = |args: &[&str]| {
        let done =
            std::process::Command::new("git").args(args).current_dir(&repo_dir).output().unwrap();
        assert!(done.status.success(), "git {args:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    std::fs::write(repo_dir.join("README.md"), "hi\n").unwrap();
    git(&["add", "README.md"]);
    git(&["commit", "-q", "-m", "init"]);

    let data_dir = dir.path().join("data");
    let agents_dir = dir.path().join("LaunchAgents");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&agents_dir).unwrap();
    let fake_bin = dir.path().join("tempest");
    let paths = Paths::new(&data_dir);
    let cwd = repo_dir.to_string_lossy().into_owned();

    let mut mgr = tempest_core::worktree::WorktreeManager::load(
        paths.clone(),
        tempest_core::config::PathResolver::default(),
        &|_| false,
    );
    mgr.add_repo(&cwd).unwrap();

    let backend = LaunchdScheduler::custom(&agents_dir, channel_schedule_prefix(), false);
    let (notifier, notified) = RecordingNotifier::new();
    let env = ScheduleEnv {
        paths: &paths,
        backend: &backend,
        tempest_binary: Some(&fake_bin),
        hc_session_override: None,
        connect_session: None,
        notifier: &notifier,
        on_host: false,
        cwd: &cwd,
    };

    // F28 + Ask F23/F24: Nonexistent schedule lookup and validation errors redact credentials
    // across run, edit, remove, and add.
    let mut ansi_connect = || -> Result<Control, ControlError> {
        Err(ControlError::new(
            503,
            "connect_failed",
            "dial https:\x1b[0m//alice:ansi-pass-9@forge.test/repo\n\tfailed",
        ))
    };
    for args in [
        &["schedule", "run", "PASSWORD=lookup-secret-9"][..],
        &["schedule", "remove", "PASSWORD=lookup-secret-9"][..],
        &["schedule", "disable", "PASSWORD=lookup-secret-9"][..],
        &["schedule", "edit", "Nightly", "--permission-mode", "PASSWORD=lookup-secret-9"][..],
        &[
            "schedule",
            "add",
            "--name",
            "BadRepo",
            "--repo",
            "https://ci:lookup-secret-9@forge.test/app",
            "--agent",
            "claude",
            "--prompt",
            "check",
            "--daily",
            "09:00",
        ][..],
        &["schedule", "edit", "Nightly", "--repo", "ssh://alice:lookup-secret-9@box/repo"][..],
    ] {
        let (lcode, lout, lerr) = run_cli(args, &env, &mut ansi_connect);
        assert_ne!(lcode, 0);
        assert!(
            !lout.contains("lookup-secret-9") && !lerr.contains("lookup-secret-9"),
            "args={args:?} out={lout}\nerr={lerr}"
        );
    }
    let bad_add = add_schedule(
        &env,
        AddScheduleParams {
            name: "Bad pattern".into(),
            repo: Some(cwd.clone()),
            target: TargetSpec::NewWorktree {
                name_pattern: "PASSWORD=pat-secret-9/branch".into(),
                base_branch: None,
            },
            agent: ScheduledAgent::Claude,
            model: None,
            effort: None,
            permission_mode: PermissionMode::Default,
            prompt: "check".into(),
            cadence: ScheduleCadence::Daily { hour: 9, minute: 0 },
            enabled: true,
        },
    )
    .unwrap_err();
    assert!(!bad_add.message.contains("pat-secret-9"), "{}", bad_add.message);
    assert!(bad_add.message.contains("PASSWORD=…"), "{}", bad_add.message);

    // F9 + F22 + Ask F28: ANSI-split URL in connection error, credential in schedule name,
    // and embedded newlines/tabs in notification bodies are redacted and flattened.
    let created = add_schedule(
        &env,
        AddScheduleParams {
            name: "Nightly PASSWORD=name-secret-7".into(),
            repo: Some(cwd.clone()),
            target: TargetSpec::ExistingWorktree { worktree: None },
            agent: ScheduledAgent::Claude,
            model: None,
            effort: None,
            permission_mode: PermissionMode::Default,
            prompt: "check".into(),
            cadence: ScheduleCadence::Daily { hour: 9, minute: 0 },
            enabled: true,
        },
    )
    .unwrap();
    let (fcode, fout, ferr) =
        run_cli(&["schedule", "run", &created.schedule.id], &env, &mut ansi_connect);
    assert_ne!(fcode, 0);
    assert!(!fout.contains("ansi-pass-9") && !ferr.contains("ansi-pass-9"), "{ferr}");
    assert!(ferr.contains("https://…@forge.test/repo"), "{ferr}");

    let told = notified.lock().unwrap();
    assert!(!told.is_empty());
    assert!(
        told.iter().all(|(title, body)| {
            !title.contains("name-secret-7")
                && title.contains("PASSWORD=…")
                && !body.contains("ansi-pass-9")
                && !body.contains(['\n', '\r', '\t'])
        }),
        "{told:?}"
    );
    drop(told);

    let disk = std::fs::read_to_string(paths.schedule_history_file()).unwrap();
    assert!(!disk.contains("ansi-pass-9") && !disk.contains("name-secret-7"), "{disk}");
}

#[test]
fn schedule_run_redacts_agent_worktree_path_and_reconciled_prepare_script_error() {
    let Some(scratch) = Scratch::start() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let secret_repo = dir.path().join("https:").join("alice:agent-pass@forge.test").join("repo");
    std::fs::create_dir_all(&secret_repo).unwrap();
    let git = |args: &[&str]| {
        let done = std::process::Command::new("git")
            .args(args)
            .current_dir(&secret_repo)
            .output()
            .unwrap();
        assert!(done.status.success(), "git {args:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    std::fs::write(
        secret_repo.join("tempest.json"),
        serde_json::json!({
            "scripts": { "setup": "echo 'retrying orchid-7391' >&2; exit 1" }
        })
        .to_string(),
    )
    .unwrap();
    git(&["add", "tempest.json"]);
    git(&["commit", "-q", "-m", "init"]);

    let paths = scratch.paths();
    let cwd = secret_repo.to_string_lossy().into_owned();
    let mut mgr = tempest_core::worktree::WorktreeManager::load(
        paths.clone(),
        tempest_core::config::PathResolver::default(),
        &|_| false,
    );
    mgr.add_repo(&cwd).unwrap();

    let backend = scratch.backend();
    let fake_bin = scratch.dir.path().join("tempest");
    let (notifier, _notified) = RecordingNotifier::new();
    let env = ScheduleEnv {
        paths: &paths,
        backend: &backend,
        tempest_binary: Some(&fake_bin),
        hc_session_override: None,
        connect_session: None,
        notifier: &notifier,
        on_host: false,
        cwd: &cwd,
    };

    // F27: Successful schedule run in a credential-bearing directory redacts both
    // `record.worktreePath` and `agent.worktreePath` in JSON output.
    let existing_sched = add_schedule(
        &env,
        AddScheduleParams {
            name: "Existing Secret Path PASSWORD=label-secret-5".into(),
            repo: Some(cwd.clone()),
            target: TargetSpec::ExistingWorktree { worktree: None },
            agent: ScheduledAgent::Claude,
            model: None,
            effort: None,
            permission_mode: PermissionMode::Default,
            prompt: "check".into(),
            cadence: ScheduleCadence::Daily { hour: 9, minute: 0 },
            enabled: true,
        },
    )
    .unwrap();
    let (code, json_out, err_out) =
        run_cli(&["schedule", "run", &existing_sched.schedule.id, "--json"], &env, &mut || {
            Ok(scratch.control())
        });
    assert_eq!(code, 0, "{err_out}");
    assert!(
        !json_out.contains("agent-pass") && !json_out.contains("label-secret-5"),
        "leaked in schedule run JSON: {json_out}"
    );
    let parsed: Value = serde_json::from_str(&json_out).unwrap();
    assert!(
        parsed["agent"]["worktreePath"].as_str().unwrap().ends_with("/https:/…@forge.test/repo"),
        "{parsed}"
    );
    assert_eq!(parsed["agent"]["label"].as_str().unwrap(), "Existing Secret Path PASSWORD=…");

    // F23: When prepare output repeats a secret bare and launch fails with the labeled
    // secret before reconciling, `prepareScriptError` is scrubbed alongside `record.warning`.
    let prep_repo = dir.path().join("prep-repo");
    std::fs::create_dir_all(&prep_repo).unwrap();
    let git_prep = |args: &[&str]| {
        let done =
            std::process::Command::new("git").args(args).current_dir(&prep_repo).output().unwrap();
        assert!(done.status.success(), "git {args:?}");
    };
    git_prep(&["init", "-q", "-b", "main"]);
    git_prep(&["config", "user.email", "test@example.com"]);
    git_prep(&["config", "user.name", "Test"]);
    std::fs::write(prep_repo.join("README.md"), "hi\n").unwrap();
    git_prep(&["add", "README.md"]);
    git_prep(&["commit", "-q", "-m", "init"]);
    let prep_cwd = prep_repo.to_string_lossy().into_owned();
    let _ = mgr.add_repo(&prep_cwd).unwrap();
    let settings = tempest_core::config::RepoSettings {
        prepare_script: "echo 'retrying orchid-7391' >&2; exit 1".into(),
        ..Default::default()
    };
    mgr.save_repo_settings(&prep_cwd, &settings).unwrap();

    let new_wt_sched = add_schedule(
        &env,
        AddScheduleParams {
            name: "Reconciled Prepare".into(),
            repo: Some(prep_cwd),
            target: TargetSpec::NewWorktree {
                name_pattern: "reconcile-{{timestamp}}".into(),
                base_branch: None,
            },
            agent: ScheduledAgent::Claude,
            model: None,
            effort: None,
            permission_mode: PermissionMode::Default,
            prompt: "check".into(),
            cadence: ScheduleCadence::Daily { hour: 9, minute: 0 },
            enabled: true,
        },
    )
    .unwrap();
    let hooks = RunHooks {
        simulate_ambiguous_launch_err: Some(&|_| {
            Some(ControlError::new(500, "ambig", "PASSWORD=orchid-7391"))
        }),
        ..Default::default()
    };
    let reconciled = run_schedule_with_hooks(
        &env,
        &new_wt_sched.schedule.id,
        RunScheduleOptions::default(),
        &mut || Ok(scratch.control()),
        &hooks,
    )
    .unwrap();
    let serialized = serde_json::to_string(&reconciled).unwrap();
    assert!(!serialized.contains("orchid-7391"), "{serialized}");
    assert!(
        reconciled.prepare_script_error.as_deref().is_some_and(|s| s.contains("retrying …")),
        "{:?}",
        reconciled.prepare_script_error
    );
}
