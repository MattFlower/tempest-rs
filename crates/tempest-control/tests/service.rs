//! Agent control against a scratch herdr-core, with a stand-in agent: a
//! shell script that reports its status the way an agent's hooks would.
//! Skipped when `hc` is not installed.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tempest_control::service::{Caller, Control};
use tempest_control::types::{
    ActivityLabel, AgentKind, ControlError, Delivery, ExitCode, LaunchAgentParams,
    SendMessageParams, WaitStatus, WaitTarget,
};
use tempest_core::config::Paths;
use tempest_hc::{HcClient, find_hc};

/// Reads lines as prompts. Each is a short turn; one containing "ask"
/// stops at a permission prompt until it is answered.
const FAKE_AGENT: &str = r#"#!/bin/sh
status() { printf '\033]7501;state=%s:app=claude\033\\' "$1"; }
status idle
while IFS= read -r line; do
  status working
  sleep 0.3
  case "$line" in
    *ask*)
      status blocked:kind=permission
      IFS= read -r answer
      echo "answered: $answer"
      status working
      sleep 0.2
      ;;
  esac
  echo "got: $line"
  status idle
done
"#;

struct Scratch {
    socket: PathBuf,
    client: HcClient,
    dir: tempfile::TempDir,
}

impl Scratch {
    fn start() -> Option<Scratch> {
        let hc = find_hc(&std::env::var("PATH").unwrap_or_default())?;
        let dir = tempfile::Builder::new().prefix("tc").tempdir_in("/tmp").unwrap();
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let number = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let session = format!("tc-{}-{number}", std::process::id());
        let socket = dir.path().join("herdr-core").join(&session).join(format!("{session}.sock"));
        let started = std::process::Command::new(&hc)
            .args(["server", "start"])
            .env("HC_SESSION", &session)
            .env("XDG_STATE_HOME", dir.path())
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

        // A data directory whose "claude" and "codex" are the stand-in, and
        // one repository to launch into.
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let agent = dir.path().join("fake-agent");
        std::fs::write(&agent, FAKE_AGENT).unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = serde_json::json!({
            "claudePath": agent, "codexPath": agent, "claudeArgs": [], "codexArgs": [],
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
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "first",
        ]);

        let scratch = Scratch { socket, client, dir };
        scratch.control(None).manager().add_repo(&repo.to_string_lossy()).unwrap();
        Some(scratch)
    }

    fn repo(&self) -> String {
        self.dir.path().join("repo").canonicalize().unwrap().to_string_lossy().into_owned()
    }

    /// A caller: an agent tab when `agent_id` is given, else a plain shell
    /// in the repository.
    fn control(&self, agent_id: Option<&str>) -> Control {
        let caller = Caller {
            agent_id: agent_id.map(str::to_owned),
            worktree_path: None,
            cwd: self.repo(),
            hc_terminal: None,
        };
        let client = HcClient::connect_socket(&self.socket).unwrap();
        let mut control = Control::new(client, Paths::new(self.dir.path().join("data")), caller);
        control.wait_slice = Duration::from_secs(2);
        control.poll = Duration::from_millis(50);
        control
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = self.client.stop_server();
    }
}

fn launch(control: &mut Control, agent: AgentKind, from: Option<&str>) -> String {
    let launched = control
        .launch(LaunchAgentParams {
            agent: Some(agent),
            from_agent_id: from.map(str::to_owned),
            label: Some(" Worker ".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(launched.kind, agent);
    assert_eq!(launched.label, "Worker");
    launched.id
}

fn send(control: &mut Control, target: &str, message: &str) -> Result<Delivery, ControlError> {
    let params = SendMessageParams {
        target_id: target.into(),
        message: message.into(),
        ..Default::default()
    };
    control.send(params).map(|result| result.delivered)
}

const LONG: Option<Duration> = Some(Duration::from_secs(30));

fn code(error: ControlError) -> String {
    error.code
}

#[test]
fn agents_are_launched_messaged_read_and_waited_for() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let mut shell = scratch.control(None);

    // Launch: the caller's worktree by default, with Tempest's labels.
    let first = launch(&mut shell, AgentKind::Claude, None);
    let listed = shell.agents(None, false).unwrap();
    assert_eq!(listed.len(), 1);
    let info = &listed[0];
    assert_eq!(
        (info.id.as_str(), info.kind, info.label.as_str()),
        (first.as_str(), AgentKind::Claude, "Worker")
    );
    assert_eq!(info.worktree_path, scratch.repo());
    assert!(info.running && info.parent_agent_id.is_none());
    // No hook helper is installed here, and the listing says so.
    assert!(!info.activity_capabilities.idle);

    // A plain terminal of Tempest's is not an agent and cannot be targeted.
    assert_eq!(shell.agent_error("not-there"), "agent_not_found");

    // The stand-in reports like a hooked agent, so mark it as one.
    scratch.mark_hooked(&first);
    let idle = shell.wait(&first, WaitTarget::Idle, LONG).unwrap();
    assert_eq!((idle.status, idle.exit_code), (WaitStatus::Idle, ExitCode::Idle));

    // A message is typed in and its turn can be waited for.
    assert_eq!(send(&mut shell, &first, "hello\x1b[201~ there").unwrap(), Delivery::Immediate);
    let done = shell.wait(&first, WaitTarget::Any, LONG).unwrap();
    assert_eq!(done.status, WaitStatus::Idle);
    let output = shell.read(&first, 50).unwrap();
    assert!(output.text.contains("got: hello there"), "{}", output.text);
    assert!(output.running);
    let inbox = shell.messages(Some(&first), None, false).unwrap();
    assert_eq!(inbox.messages.len(), 1);
    assert_eq!(inbox.messages[0].text, "hello there", "escape sequences are removed");
    assert!(inbox.messages[0].from_agent_id.is_none(), "a shell is no agent");
    assert_eq!(code(send(&mut shell, &first, "  ").unwrap_err()), "invalid_request");

    // A permission prompt: reported, not typed into, then answered with --now.
    send(&mut shell, &first, "please ask").unwrap();
    let blocked = shell.wait(&first, WaitTarget::Any, LONG).unwrap();
    assert_eq!((blocked.status, blocked.exit_code), (WaitStatus::NeedsInput, ExitCode::NeedsInput));
    assert_eq!(blocked.activity_state, ActivityLabel::NeedsInput);
    assert_eq!(code(send(&mut shell, &first, "more work").unwrap_err()), "agent_needs_input");
    let answer = SendMessageParams {
        target_id: first.clone(),
        message: "y".into(),
        raw: true,
        now: true,
        ..Default::default()
    };
    shell.send(answer).unwrap();
    assert_eq!(shell.wait(&first, WaitTarget::Idle, LONG).unwrap().status, WaitStatus::Idle);
    assert!(shell.read(&first, 50).unwrap().text.contains("answered: y"));

    // A second agent, launched by the first: lineage, headers and replies.
    let mut as_first = scratch.control(Some(&first));
    let second = launch(&mut as_first, AgentKind::Codex, None);
    scratch.mark_hooked(&second);
    let me = as_first.whoami().unwrap();
    assert_eq!(me.agent_id.as_deref(), Some(first.as_str()));
    assert_eq!(me.kind, Some(AgentKind::Claude));
    let child =
        shell.agents(None, true).unwrap().into_iter().find(|agent| agent.id == second).unwrap();
    assert_eq!(child.parent_agent_id.as_deref(), Some(first.as_str()));
    assert_eq!(code(as_first.wait(&first, WaitTarget::Any, LONG).unwrap_err()), "invalid_request");

    as_first.wait(&second, WaitTarget::Idle, LONG).unwrap();
    let sent = as_first
        .send(SendMessageParams {
            target_id: second.clone(),
            message: "status?".into(),
            ..Default::default()
        })
        .unwrap();
    assert!(sent.header_attached);
    as_first.wait(&second, WaitTarget::Idle, LONG).unwrap();
    let seen = as_first.read(&second, 50).unwrap().text;
    assert!(seen.contains(&format!("[Tempest message from claude agent {first}")), "{seen}");

    // The second replies while the first waits for a message from it.
    let replier = {
        let mut as_second = scratch.control(Some(&second));
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            as_second.reply("all done".into(), None, false, false).unwrap()
        })
    };
    let woke = as_first.wait(&second, WaitTarget::Message, LONG).unwrap();
    assert_eq!((woke.status, woke.exit_code), (WaitStatus::Message, ExitCode::Message));
    let message = woke.message.unwrap();
    assert_eq!(
        (message.text.as_str(), message.from_agent_id.as_str()),
        ("all done", second.as_str())
    );
    assert_eq!(message.from_kind, AgentKind::Codex);
    assert_eq!(replier.join().unwrap().target_id, first);
    let mine = as_first.messages(None, None, false).unwrap();
    assert_eq!(mine.messages.last().unwrap().text, "all done");

    // A wait that runs out of time says so.
    let timed_out =
        shell.wait(&second, WaitTarget::Exit, Some(Duration::from_millis(300))).unwrap();
    assert_eq!((timed_out.status, timed_out.exit_code), (WaitStatus::Timeout, ExitCode::Timeout));

    // Stopping an agent ends a wait for its exit.
    assert_eq!(shell.sessions().unwrap().len(), 2);
    assert!(shell.stop_session(&second).unwrap());
    let exited = shell.wait(&second, WaitTarget::Exit, LONG).unwrap();
    assert_eq!((exited.status, exited.exit_code), (WaitStatus::Exited, ExitCode::Idle));
    assert_eq!(shell.wait(&second, WaitTarget::Idle, LONG).unwrap().exit_code, ExitCode::Exited);
    assert_eq!(code(send(&mut shell, &second, "anyone?").unwrap_err()), "agent_not_running");
    assert_eq!(shell.stop_all_sessions().unwrap(), (1, 0));
    assert!(!shell.stop_session("nothing").unwrap());
}

trait Probe {
    fn agent_error(&mut self, id: &str) -> String;
}

impl Probe for Control {
    fn agent_error(&mut self, id: &str) -> String {
        self.read(id, 1).unwrap_err().code
    }
}

impl Scratch {
    /// Record that an agent reports through hooks, as a real launch with
    /// the hook helper installed would.
    fn mark_hooked(&self, agent_id: &str) {
        let wanted = std::collections::BTreeMap::from([(
            tempest_hc::labels::TERMINAL.to_owned(),
            agent_id.to_owned(),
        )]);
        let terminal = self.client.list(&wanted).unwrap().remove(0);
        let hooked = std::collections::BTreeMap::from([(
            tempest_hc::labels::HOOKS.to_owned(),
            "1".to_owned(),
        )]);
        self.client.label(&terminal.address, &hooked).unwrap();
    }
}

#[test]
fn what_cannot_be_observed_is_refused_up_front() {
    let Some(scratch) = Scratch::start() else {
        return;
    };
    let mut shell = scratch.control(None);
    // Launched without the hook helper: nothing will report its turns.
    let agent = launch(&mut shell, AgentKind::Claude, None);
    let refused = shell.wait(&agent, WaitTarget::Idle, LONG).unwrap();
    assert_eq!(
        (refused.status, refused.exit_code),
        (WaitStatus::Unsupported, ExitCode::Unsupported)
    );
    assert!(refused.reason.unwrap().contains("hooks"));
    // The same through the command line, as JSON and as exit codes.
    let run = |line: &str| {
        let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut input: &[u8] = b"";
        let mut io = tempest_control::cli::Io { out: &mut out, err: &mut err, stdin: &mut input };
        let mut connect = || Ok(scratch.control(None));
        let code = tempest_control::cli::run(&args, &mut io, &mut connect);
        (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    };
    let (exit, out, _) = run("agent list --all --json");
    let listed: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(exit, 0);
    assert_eq!(listed["agents"][0]["id"], agent.as_str());
    assert_eq!(listed["agents"][0]["kind"], "claude");
    assert_eq!(listed["agents"][0]["activityCapabilities"]["needsInput"], false);
    let (exit, out, _) = run(&format!("agent wait {agent} --for exit --timeout 0.2"));
    assert_eq!(exit, 124);
    assert!(
        out.starts_with(&format!("Timed out waiting for agent {agent} (claude; state: ")),
        "{out}"
    );
    let (exit, out, _) = run(&format!("agent wait {agent}"));
    assert_eq!(exit, 4);
    assert!(out.starts_with("Unsupported: "), "{out}");
    let (exit, _, err) = run("agent read no-such-agent");
    assert_eq!((exit, err.as_str()), (1, "Error: Agent not found: no-such-agent\n"));
    let (exit, out, _) = run("sessions");
    assert_eq!(exit, 0);
    assert!(out.starts_with("ID") && out.contains("claude"), "{out}");
    let (_, out, _) = run("repo list");
    assert!(out.contains("repo") && out.contains("git"), "{out}");
    let (_, out, _) = run("worktree list --json");
    let listed: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(listed["worktrees"][0]["activityState"], "unknown");
    assert_eq!(listed["workspaces"], listed["worktrees"], "also under its old name");

    // Its exit can still be waited for.
    assert!(shell.stop_session(&agent).unwrap());
    assert_eq!(shell.wait(&agent, WaitTarget::Exit, LONG).unwrap().status, WaitStatus::Exited);

    let params =
        LaunchAgentParams { agent: Some(AgentKind::Codex), plan_mode: true, ..Default::default() };
    assert_eq!(code(shell.launch(params).unwrap_err()), "unsupported_option");
    let nowhere = LaunchAgentParams {
        agent: Some(AgentKind::Claude),
        worktree: Some("nope".into()),
        ..Default::default()
    };
    assert_eq!(code(shell.launch(nowhere).unwrap_err()), "workspace_not_found");
    let _ = Path::new("/");
}

#[test]
fn stopping_everything_spares_the_terminal_that_asked() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let mut shell = scratch.control(None);
    launch(&mut shell, AgentKind::Claude, None);
    launch(&mut shell, AgentKind::Codex, None);
    let before = shell.sessions().unwrap();
    assert_eq!(before.len(), 2);

    // Run from inside the first of them, as an agent running
    // `tempest sessions stop --all` would be.
    let caller = Caller {
        agent_id: None,
        worktree_path: None,
        cwd: scratch.repo(),
        hc_terminal: Some(before[0].address.clone()),
    };
    let client = HcClient::connect_socket(&scratch.socket).unwrap();
    let inside = Control::new(client, Paths::new(scratch.dir.path().join("data")), caller);
    assert_eq!(inside.stop_all_sessions().unwrap(), (1, 0));
    let left: Vec<_> = shell.sessions().unwrap().into_iter().map(|t| t.address).collect();
    assert_eq!(left, [before[0].address.clone()]);
}

/// Stand-ins that print what reaches them, byte for byte as `cat -v`
/// shows it: one that asks for bracketed pastes, as every agent's prompt
/// does, and one that does not.
const PASTE_AGENT: &str =
    "#!/bin/sh\nprintf '\\033[?2004h'\nstty -icanon -echo min 1\nexec cat -v\n";
const PLAIN_AGENT: &str = "#!/bin/sh\nstty -icanon -echo min 1\nexec cat -v\n";

impl Scratch {
    /// Make `kind`'s program the script given.
    fn use_agent(&self, kind: &str, script: &str) {
        let program = self.dir.path().join(format!("{kind}-agent"));
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let file = self.dir.path().join("data").join("config.json");
        let mut config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        config[format!("{kind}Path")] = serde_json::json!(program);
        std::fs::write(&file, config.to_string()).unwrap();
    }
}

#[test]
fn a_paste_is_bracketed_and_not_submitted() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    scratch.use_agent("claude", PASTE_AGENT);
    scratch.use_agent("codex", PLAIN_AGENT);
    let mut shell = scratch.control(None);
    let pastes = launch(&mut shell, AgentKind::Claude, None);
    let plain = launch(&mut shell, AgentKind::Codex, None);
    // Refused until the program has started and asked for bracketed pastes.
    let deadline = Instant::now() + Duration::from_secs(10);
    while let Err(error) = shell.paste(&pastes, "first line\nsecond\x1b[201~ line") {
        assert_eq!(error.code, "paste_unsupported");
        assert!(Instant::now() < deadline, "the stand-in never asked for bracketed pastes");
        std::thread::sleep(Duration::from_millis(200));
    }
    let text = loop {
        let text = shell.read(&pastes, 20).unwrap().text;
        if text.contains("^[[201~") || Instant::now() > deadline {
            break text;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    // Wrapped in one paste, its own end-of-paste marker cleaned out, and
    // no Enter after it.
    assert!(text.contains("^[[200~first line\nsecond line^[[201~"), "{text}");
    assert!(!text.contains("^M"), "{text}");
    // Not a message, so not in the inbox.
    assert!(shell.messages(Some(&pastes), None, false).unwrap().messages.is_empty());

    // Where it would be typed as keys, its newlines would send it.
    assert_eq!(code(shell.paste(&plain, "x\ny").unwrap_err()), "paste_unsupported");
    assert_eq!(code(shell.paste(&pastes, " \n ").unwrap_err()), "bad_request");
}
