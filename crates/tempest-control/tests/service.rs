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
            host: None,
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
        host: None,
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

#[test]
fn host_mode_agent_control_launches_messages_shows_pages_and_refuses_worktree_ops() {
    use tempest_control::service::HostContext;
    use tempest_control::types::CreateWorktreeParams;
    use tempest_core::host_helpers::parse_remote_show_label;

    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let folder_dir = tempfile::tempdir().unwrap();
    let folder = folder_dir.path().canonicalize().unwrap().to_string_lossy().into_owned();
    // Put a fake `claude` on PATH inside the scratch bin so `launch_on_host` finds it.
    let bin_dir = scratch.dir.path().join("host-bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let fake_claude = bin_dir.join("claude");
    std::fs::write(&fake_claude, FAKE_AGENT).unwrap();
    std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    let fake_hook = bin_dir.join("tempest-hook");
    std::fs::write(&fake_hook, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&fake_hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let fake_tempest = bin_dir.join("tempest");
    std::fs::write(&fake_tempest, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&fake_tempest, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Separate host data directory with NO repos.json.
    let host_data = tempfile::tempdir().unwrap();
    let make_host_control = |agent_id: Option<&str>, hc_terminal: Option<String>| {
        let caller = Caller {
            agent_id: agent_id.map(str::to_owned),
            worktree_path: Some(format!("ssh://buildbox{folder}")),
            cwd: folder.clone(),
            hc_terminal,
            host: Some(HostContext { machine: "buildbox".into(), folder: folder.clone() }),
        };
        let client = HcClient::connect_socket(&scratch.socket).unwrap();
        let mut control = Control::new(client, Paths::new(host_data.path()), caller);
        control.hook_binary = Some(fake_hook.clone());
        control.mcp_binary = Some(fake_tempest.clone());
        control.mcp_hint = true;
        control.wait_slice = Duration::from_secs(2);
        control.poll = Duration::from_millis(50);
        control
    };

    let mut host = make_host_control(None, None);
    // Repo and worktree management tools are refused cleanly on a host.
    assert_eq!(code(host.repos_checked().unwrap_err()), "unsupported_on_host");
    assert_eq!(code(host.worktrees(None).unwrap_err()), "unsupported_on_host");
    assert_eq!(
        code(
            host.create_worktree(CreateWorktreeParams {
                name: "feat".into(),
                ..Default::default()
            })
            .unwrap_err()
        ),
        "unsupported_on_host"
    );
    // Cross-host launch and listing are refused cleanly.
    assert_eq!(
        code(
            host.launch(LaunchAgentParams {
                agent: Some(AgentKind::Claude),
                worktree: Some("ssh://otherbox/tmp".into()),
                ..Default::default()
            })
            .unwrap_err()
        ),
        "cross_host_unsupported"
    );
    assert_eq!(
        code(host.agents(Some("ssh://otherbox/tmp"), false).unwrap_err()),
        "cross_host_unsupported"
    );

    // Start two stand-in agents on the "host" core with host labels so we never run a real CLI.
    let start_standin = |id: &str, parent: Option<&str>| {
        let mut labels = std::collections::BTreeMap::from([
            (tempest_hc::labels::OWNER.to_owned(), "1".to_owned()),
            (tempest_hc::labels::TERMINAL.to_owned(), id.to_owned()),
            (tempest_hc::labels::WORKTREE.to_owned(), format!("ssh://buildbox{folder}")),
            (tempest_hc::labels::KIND.to_owned(), "claude".to_owned()),
            (tempest_hc::labels::LABEL.to_owned(), "Host Claude".to_owned()),
            (tempest_hc::labels::HOOKS.to_owned(), "1".to_owned()),
        ]);
        if let Some(p) = parent {
            labels.insert(tempest_hc::labels::PARENT.to_owned(), p.to_owned());
        }
        scratch
            .client
            .run(tempest_hc::RunParams {
                argv: vec![fake_claude.to_string_lossy().into_owned()],
                cwd: Some(folder.clone()),
                labels,
                cols: 100,
                rows: 30,
                ..Default::default()
            })
            .unwrap()
    };

    let t1 = start_standin("host-agent-1", None);
    let t2 = start_standin("host-agent-2", Some("host-agent-1"));

    // list_agents defaults to the caller's host folder and works without repos.json.
    let listed = host.agents(None, false).unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|a| a.worktree_path == format!("ssh://buildbox{folder}")));
    assert_eq!(host.agents(Some(&folder), false).unwrap().len(), 2);

    // whoami works in host mode.
    let mut as_first = make_host_control(Some("host-agent-1"), Some(t1.address.clone()));
    let me = as_first.whoami().unwrap();
    assert_eq!(me.agent_id.as_deref(), Some("host-agent-1"));
    assert_eq!(me.worktree_path.as_deref(), Some(format!("ssh://buildbox{folder}").as_str()));
    assert_eq!(me.repo_id, None);

    // send, read, wait, reply, inbox all work on the host.
    as_first.wait("host-agent-2", WaitTarget::Idle, LONG).unwrap();
    as_first
        .send(SendMessageParams {
            target_id: "host-agent-2".into(),
            message: "ping from host".into(),
            ..Default::default()
        })
        .unwrap();
    as_first.wait("host-agent-2", WaitTarget::Idle, LONG).unwrap();
    let out = as_first.read("host-agent-2", 50).unwrap();
    assert!(out.text.contains("got:") && out.text.contains("ping from host"), "{}", out.text);

    let mut as_second = make_host_control(Some("host-agent-2"), Some(t2.address.clone()));
    as_second.reply("pong from host".into(), None, false, false).unwrap();
    let inbox = as_first.messages(None, None, false).unwrap();
    assert_eq!(inbox.messages.last().unwrap().text, "pong from host");

    // show_page on a host writes `<counter>:id:<uuid>` (never a raw file path),
    // and rapid back-to-back calls strictly increment the counter even within
    // the same millisecond.
    let uuid = "12345678-1234-1234-1234-123456789abc";
    let page_file = host_data.path().join("mcp-pages").join(format!("{uuid}.html"));
    assert!(as_first.show_page(&page_file));
    let shown_1 = scratch.client.get(&t1.address).unwrap().labels[tempest_hc::labels::SHOW].clone();
    let (c1, parsed_uuid) = parse_remote_show_label(&shown_1)
        .unwrap_or_else(|| panic!("expected remote show label, got {shown_1:?}"));
    assert_eq!(parsed_uuid, uuid);
    assert!(as_first.show_page(&page_file));
    let shown_2 = scratch.client.get(&t1.address).unwrap().labels[tempest_hc::labels::SHOW].clone();
    let (c2, _) = parse_remote_show_label(&shown_2).unwrap();
    assert!(c2 > c1, "expected strictly monotonic show counter: {c2} > {c1}");

    // Disabled agent_control in host policy refuses launch, agents, send, read, wait, whoami.
    let mut disabled = make_host_control(Some("host-agent-1"), Some(t1.address.clone()));
    disabled.mcp_tools_override = Some(tempest_core::config::McpToolConfig::all_disabled());
    assert_eq!(code(disabled.agents(None, false).unwrap_err()), "tool_disabled");
    assert_eq!(code(disabled.whoami().unwrap_err()), "tool_disabled");
    assert_eq!(code(disabled.read("host-agent-2", 10).unwrap_err()), "tool_disabled");
    assert_eq!(
        code(
            disabled
                .launch(LaunchAgentParams { agent: Some(AgentKind::Claude), ..Default::default() })
                .unwrap_err()
        ),
        "tool_disabled"
    );

    // Real host-mode `launch` with explicit empty `claude_args` does NOT add
    // `--dangerously-skip-permissions` and tags the terminal with ssh:// worktree.
    let fake_bin_dir = tempfile::tempdir().unwrap();
    let fake_claude_bin = fake_bin_dir.path().join("claude");
    std::fs::write(
        &fake_claude_bin,
        "#!/bin/sh\nprintf 'ARGS:%s\\n' \"$*\"\nwhile IFS= read -r line; do printf 'got: %s\\n' \"$line\"; done\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_claude_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut launcher_ctrl = make_host_control(Some("host-agent-1"), Some(t1.address.clone()));
    launcher_ctrl.mcp_tools_override = Some(tempest_core::config::McpToolConfig::resolved(None));
    launcher_ctrl.host_agent_args = Some(tempest_core::agents::HostAgentArgs {
        claude: Vec::new(),
        codex: None,
        pi: None,
        antigravity: None,
    });
    // Put fake_claude_bin into the host helper bin dir via mcp_binary so
    // `prepend_path` resolves our harmless fake `claude` before anything else.
    let fake_tempest = fake_bin_dir.path().join("tempest");
    std::fs::write(&fake_tempest, "#!/bin/sh\necho 'tempest 0.30.0'\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_tempest, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    launcher_ctrl.mcp_binary = Some(fake_tempest);
    launcher_ctrl.host_path_resolver = Some(tempest_core::config::PathResolver::with_search_path(
        fake_bin_dir.path().to_string_lossy().into_owned(),
    ));
    let launched = launcher_ctrl
        .launch(LaunchAgentParams {
            agent: Some(AgentKind::Claude),
            label: Some("Launched On Host".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(launched.worktree_path, format!("ssh://buildbox{folder}"));
    // Wait briefly for the fake claude to print its args and verify no
    // `--dangerously-skip-permissions` was injected.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut seen_args = String::new();
    while Instant::now() < deadline {
        if let Ok(read) = launcher_ctrl.read(&launched.id, 50)
            && read.text.contains("ARGS:")
        {
            seen_args = read.text;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(seen_args.contains("ARGS:"), "fake claude on host never printed ARGS: {seen_args:?}");
    assert!(
        !seen_args.contains("--dangerously-skip-permissions"),
        "explicit empty claude_args must not inherit --dangerously-skip-permissions: {seen_args:?}"
    );

    // Host-mode Antigravity launch allocates a private leaf dir directly under
    // /tmp or /var/tmp (no shared `/tempest-agy/` parent).
    let fake_agy_bin = fake_bin_dir.path().join("agy");
    std::fs::write(
        &fake_agy_bin,
        "#!/bin/sh\nprintf 'AGY_ARGS:%s\\n' \"$*\"\nwhile IFS= read -r line; do printf 'got: %s\\n' \"$line\"; done\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake_agy_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let fake_hook = fake_bin_dir.path().join("tempest-hook");
    std::fs::write(&fake_hook, "#!/bin/sh\necho 'tempest-hook 0.30.0'\n").unwrap();
    std::fs::set_permissions(&fake_hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    launcher_ctrl.hook_binary = Some(fake_hook);
    let agy_launched = launcher_ctrl
        .launch(LaunchAgentParams {
            agent: Some(AgentKind::Antigravity),
            label: Some("Host Agy".into()),
            ..Default::default()
        })
        .unwrap();
    let agy_deadline = Instant::now() + Duration::from_secs(5);
    let mut agy_args = String::new();
    while Instant::now() < agy_deadline {
        if let Ok(read) = launcher_ctrl.read(&agy_launched.id, 50)
            && read.text.contains("AGY_ARGS:")
        {
            agy_args = read.text;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(agy_args.contains("AGY_ARGS:"), "fake agy never printed args: {agy_args:?}");
    assert!(
        !agy_args.contains("/tempest-agy/"),
        "host Antigravity launch must not use shared /tempest-agy/ parent: {agy_args:?}"
    );

    // A second federated machine attached to this host's core is invisible to
    // host-mode `agents --all`, `send`, `read`, `sessions`, and `stop_session`.
    let far_root = tempfile::Builder::new().prefix("tc3").tempdir_in("/tmp").unwrap();
    let far_name = format!("far-{}", std::process::id());
    let hc_bin = find_hc(&std::env::var("PATH").unwrap_or_default()).unwrap();
    let started_far = std::process::Command::new(&hc_bin)
        .args(["server", "start"])
        .env("HC_SESSION", &far_name)
        .env("XDG_STATE_HOME", far_root.path())
        .env_remove("XDG_RUNTIME_DIR")
        .env_remove("HC_SOCKET")
        .output()
        .unwrap();
    assert!(started_far.status.success());
    let far_socket =
        far_root.path().join("herdr-core").join(&far_name).join(format!("{far_name}.sock"));
    let far_deadline = Instant::now() + Duration::from_secs(10);
    let far_client = loop {
        match HcClient::connect_socket(&far_socket) {
            Ok(client) => break client,
            Err(error) => assert!(Instant::now() < far_deadline, "{error}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let link_script = far_root.path().join("link.sh");
    std::fs::write(
        &link_script,
        format!(
            "unset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\nXDG_STATE_HOME={} exec sh -c \"$1\"\n",
            far_root.path().display(),
        ),
    )
    .unwrap();
    let via = format!("sh {}", link_script.display());
    let far_machine = "thirdbox";
    scratch.client.add_machine_via(&via, far_machine, Some(&far_name)).unwrap();
    let wait_connect = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_connect {
        if scratch
            .client
            .machines()
            .is_ok_and(|ms| ms.iter().any(|m| m.name == far_machine && m.is_connected()))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let far_labels = std::collections::BTreeMap::from([
        (tempest_hc::labels::OWNER.to_owned(), "1".to_owned()),
        (tempest_hc::labels::TERMINAL.to_owned(), "thirdbox-agent".to_owned()),
        (tempest_hc::labels::WORKTREE.to_owned(), format!("ssh://{far_machine}/tmp")),
        (tempest_hc::labels::KIND.to_owned(), "claude".to_owned()),
        (tempest_hc::labels::LABEL.to_owned(), "Thirdbox Agent".to_owned()),
    ]);
    let _far_t = scratch
        .client
        .run(tempest_hc::RunParams {
            argv: vec![fake_claude.to_string_lossy().into_owned()],
            cwd: Some("/tmp".into()),
            labels: far_labels,
            cols: 80,
            rows: 24,
            on: Some(far_machine.into()),
            ..Default::default()
        })
        .unwrap();
    let all_visible = launcher_ctrl.agents(None, true).unwrap();
    assert!(
        all_visible.iter().all(|a| a.id != "thirdbox-agent"),
        "federated thirdbox agent leaked into host-mode list --all: {all_visible:?}"
    );
    assert!(launcher_ctrl.read("thirdbox-agent", 10).is_err());
    assert!(
        launcher_ctrl
            .send(SendMessageParams {
                target_id: "thirdbox-agent".into(),
                message: "nope".into(),
                ..Default::default()
            })
            .is_err()
    );
    assert!(!launcher_ctrl.stop_session("thirdbox-agent").unwrap());

    // Finding 3: a local caller with a duplicate live terminal id on both the
    // local core and a federated host resolves consistently to the local
    // terminal across `agents()`, `read()`, and `send()`.
    let dup_id = "dup-local-vs-remote-id";
    let local_dup_labels = std::collections::BTreeMap::from([
        (tempest_hc::labels::OWNER.to_owned(), "1".to_owned()),
        (tempest_hc::labels::TERMINAL.to_owned(), dup_id.to_owned()),
        (tempest_hc::labels::WORKTREE.to_owned(), folder.clone()),
        (tempest_hc::labels::KIND.to_owned(), "claude".to_owned()),
        (tempest_hc::labels::LABEL.to_owned(), "Local Dup".to_owned()),
    ]);
    let remote_dup_labels = std::collections::BTreeMap::from([
        (tempest_hc::labels::OWNER.to_owned(), "1".to_owned()),
        (tempest_hc::labels::TERMINAL.to_owned(), dup_id.to_owned()),
        (tempest_hc::labels::WORKTREE.to_owned(), format!("ssh://{far_machine}/tmp")),
        (tempest_hc::labels::KIND.to_owned(), "claude".to_owned()),
        (tempest_hc::labels::LABEL.to_owned(), "Remote Dup".to_owned()),
    ]);
    let _remote_dup = scratch
        .client
        .run(tempest_hc::RunParams {
            argv: vec!["/bin/sh".into(), "-c".into(), "echo REMOTE_DUP_MARKER; sleep 30".into()],
            cwd: Some("/tmp".into()),
            labels: remote_dup_labels,
            cols: 80,
            rows: 24,
            on: Some(far_machine.into()),
            ..Default::default()
        })
        .unwrap();
    let _local_dup = scratch
        .client
        .run(tempest_hc::RunParams {
            argv: vec!["/bin/sh".into(), "-c".into(), "echo LOCAL_DUP_MARKER; sleep 30".into()],
            cwd: Some(folder.clone()),
            labels: local_dup_labels,
            cols: 80,
            rows: 24,
            ..Default::default()
        })
        .unwrap();
    let mut local_ctrl = Control::new(
        scratch.client.clone(),
        Paths::new(scratch.dir.path().to_path_buf()),
        Caller::default(),
    );
    let listed = local_ctrl.agents(None, true).unwrap();
    let dup_entry = listed.iter().find(|a| a.id == dup_id).expect("dup agent listed");
    assert_eq!(dup_entry.label, "Local Dup", "local must win over remote duplicate");
    let dup_deadline = Instant::now() + Duration::from_secs(5);
    let mut dup_text = String::new();
    while Instant::now() < dup_deadline {
        if let Ok(read) = local_ctrl.read(dup_id, 50)
            && read.text.contains("LOCAL_DUP_MARKER")
        {
            dup_text = read.text;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(dup_text.contains("LOCAL_DUP_MARKER"), "read targeted wrong terminal: {dup_text:?}");
    assert!(!dup_text.contains("REMOTE_DUP_MARKER"));

    // Finding 8: `sessions stop` prefers an exact core address over a colliding
    // `tempest.terminal` label, and applies local-over-remote precedence for
    // label-only stops.
    let decoy_labels = std::collections::BTreeMap::from([
        (tempest_hc::labels::OWNER.to_owned(), "1".to_owned()),
        // Label deliberately collides with `_remote_dup.address`!
        (tempest_hc::labels::TERMINAL.to_owned(), _remote_dup.address.clone()),
        (tempest_hc::labels::WORKTREE.to_owned(), folder.clone()),
        (tempest_hc::labels::KIND.to_owned(), "claude".to_owned()),
        (tempest_hc::labels::LABEL.to_owned(), "Address Collision Decoy".to_owned()),
    ]);
    let decoy = scratch
        .client
        .run(tempest_hc::RunParams {
            argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
            cwd: Some(folder.clone()),
            labels: decoy_labels,
            cols: 80,
            rows: 24,
            ..Default::default()
        })
        .unwrap();
    // Stopping by exact core address kills `_remote_dup`, NOT `decoy`.
    assert!(local_ctrl.stop_session(&_remote_dup.address).unwrap());
    let still_alive = local_ctrl.sessions().unwrap();
    assert!(
        still_alive.iter().any(|t| t.address == decoy.address),
        "exact address stop must not kill decoy terminal whose label matched the address"
    );
    assert!(
        !still_alive.iter().any(|t| t.address == _remote_dup.address),
        "exact address stop must kill its real owner"
    );
    let _ = local_ctrl.stop_session(&decoy.address);

    // Label-based `stop_session(dup_id)` with BOTH a live local terminal and a
    // live remote terminal kills the local terminal and spares the remote one.
    let remote_dup_2 = scratch
        .client
        .run(tempest_hc::RunParams {
            argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
            cwd: Some("/tmp".into()),
            labels: std::collections::BTreeMap::from([
                (tempest_hc::labels::OWNER.to_owned(), "1".to_owned()),
                (tempest_hc::labels::TERMINAL.to_owned(), dup_id.to_owned()),
                (tempest_hc::labels::WORKTREE.to_owned(), format!("ssh://{far_machine}/tmp")),
                (tempest_hc::labels::KIND.to_owned(), "claude".to_owned()),
            ]),
            cols: 80,
            rows: 24,
            on: Some(far_machine.into()),
            ..Default::default()
        })
        .unwrap();
    assert!(local_ctrl.stop_session(dup_id).unwrap());
    let after_label_stop = local_ctrl.sessions().unwrap();
    assert!(
        !after_label_stop.iter().any(|t| t.address == _local_dup.address),
        "label-based stop must kill local terminal"
    );
    assert!(
        after_label_stop.iter().any(|t| t.address == remote_dup_2.address),
        "label-based stop must spare remote duplicate when local terminal matched"
    );
    let _ = local_ctrl.stop_session(&remote_dup_2.address);

    // Ambiguous label-based `stop_session` across two distinct remote hosts
    // (with no live local terminal) returns `ambiguous_agent_id` and spares
    // BOTH remote terminals.
    let fourth_root = tempfile::Builder::new().prefix("tc4").tempdir_in("/tmp").unwrap();
    let fourth_name = format!("fourth-{}", std::process::id());
    let started_fourth = std::process::Command::new(&hc_bin)
        .args(["server", "start"])
        .env("HC_SESSION", &fourth_name)
        .env("XDG_STATE_HOME", fourth_root.path())
        .env_remove("XDG_RUNTIME_DIR")
        .env_remove("HC_SOCKET")
        .output()
        .unwrap();
    assert!(started_fourth.status.success());
    let fourth_socket = fourth_root
        .path()
        .join("herdr-core")
        .join(&fourth_name)
        .join(format!("{fourth_name}.sock"));
    let fourth_deadline = Instant::now() + Duration::from_secs(10);
    let fourth_client = loop {
        match HcClient::connect_socket(&fourth_socket) {
            Ok(client) => break client,
            Err(error) => assert!(Instant::now() < fourth_deadline, "{error}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let fourth_link = fourth_root.path().join("link.sh");
    std::fs::write(
        &fourth_link,
        format!(
            "unset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\nXDG_STATE_HOME={} exec sh -c \"$1\"\n",
            fourth_root.path().display(),
        ),
    )
    .unwrap();
    let fourth_machine = "fourthbox";
    scratch
        .client
        .add_machine_via(
            &format!("sh {}", fourth_link.display()),
            fourth_machine,
            Some(&fourth_name),
        )
        .unwrap();
    let wait_fourth = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_fourth {
        if scratch
            .client
            .machines()
            .is_ok_and(|ms| ms.iter().any(|m| m.name == fourth_machine && m.is_connected()))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let ambig_id = "ambig-two-remote-hosts";
    let r1 = scratch
        .client
        .run(tempest_hc::RunParams {
            argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
            cwd: Some("/tmp".into()),
            labels: std::collections::BTreeMap::from([
                (tempest_hc::labels::OWNER.to_owned(), "1".to_owned()),
                (tempest_hc::labels::TERMINAL.to_owned(), ambig_id.to_owned()),
                (tempest_hc::labels::WORKTREE.to_owned(), format!("ssh://{far_machine}/tmp")),
                (tempest_hc::labels::KIND.to_owned(), "claude".to_owned()),
            ]),
            cols: 80,
            rows: 24,
            on: Some(far_machine.into()),
            ..Default::default()
        })
        .unwrap();
    let r2 = scratch
        .client
        .run(tempest_hc::RunParams {
            argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
            cwd: Some("/tmp".into()),
            labels: std::collections::BTreeMap::from([
                (tempest_hc::labels::OWNER.to_owned(), "1".to_owned()),
                (tempest_hc::labels::TERMINAL.to_owned(), ambig_id.to_owned()),
                (tempest_hc::labels::WORKTREE.to_owned(), format!("ssh://{fourth_machine}/tmp")),
                (tempest_hc::labels::KIND.to_owned(), "claude".to_owned()),
            ]),
            cols: 80,
            rows: 24,
            on: Some(fourth_machine.into()),
            ..Default::default()
        })
        .unwrap();
    let ambig_err = local_ctrl.stop_session(ambig_id).unwrap_err();
    assert_eq!(code(ambig_err), "ambiguous_agent_id");
    let after_ambig = local_ctrl.sessions().unwrap();
    assert!(after_ambig.iter().any(|t| t.address == r1.address), "first remote must survive");
    assert!(after_ambig.iter().any(|t| t.address == r2.address), "second remote must survive");
    let _ = scratch.client.remove_machine(fourth_machine);
    let _ = fourth_client.stop_server();

    // Finding 9: host-mode `show_page` fails closed (returns false) if its
    // `mcp-pages` directory cannot be created / locked.
    let blocked_root = scratch.dir.path().join("blocked-host-data");
    std::fs::create_dir_all(&blocked_root).unwrap();
    // Place a regular file where `mcp-pages` directory would be created.
    std::fs::write(blocked_root.join("mcp-pages"), "blocker").unwrap();
    let blocked_ctrl = Control::new(
        scratch.client.clone(),
        Paths::new(blocked_root.clone()),
        Caller {
            agent_id: Some("host-agent-1".to_owned()),
            worktree_path: Some(format!("ssh://buildbox{folder}")),
            cwd: folder.clone(),
            hc_terminal: Some(t1.address.clone()),
            host: Some(HostContext { machine: "buildbox".to_owned(), folder: folder.clone() }),
        },
    );
    let blocked_page =
        blocked_root.join("mcp-pages").join("11111111-2222-3333-4444-555555555555.html");
    assert!(
        !blocked_ctrl.show_page(&blocked_page),
        "host show_page must fail closed when mcp-pages cannot be created or locked"
    );

    let _ = scratch.client.remove_machine(far_machine);
    let _ = far_client.stop_server();
}

#[test]
fn create_worktree_from_pr_and_issue_with_worktreeinclude() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let root = scratch.dir.path();
    let bare = root.join("origin.git");
    let repo = PathBuf::from(scratch.repo());
    let run_git = |cwd: &Path, args: &[&str]| {
        let done = std::process::Command::new("git").args(args).current_dir(cwd).output().unwrap();
        assert!(done.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&done.stderr));
        String::from_utf8_lossy(&done.stdout).trim().to_owned()
    };

    // Configure bare origin and push main + a PR head ref (`refs/pull/7/head`).
    run_git(root, &["init", "-q", "--bare", "-b", "main", &bare.to_string_lossy()]);
    std::fs::write(repo.join(".gitignore"), ".env\n").unwrap();
    std::fs::write(repo.join(".worktreeinclude"), ".env\n").unwrap();
    run_git(&repo, &["add", ".gitignore", ".worktreeinclude"]);
    run_git(
        &repo,
        &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "setup include"],
    );
    std::fs::write(repo.join(".env"), "SECRET=demo\n").unwrap();
    run_git(&repo, &["remote", "add", "origin", &bare.to_string_lossy()]);
    run_git(&repo, &["push", "-q", "-u", "origin", "main"]);
    // Create a PR commit on refs/pull/7/head on the bare remote.
    run_git(&repo, &["checkout", "-q", "-b", "pr-head"]);
    std::fs::write(repo.join("pr-file.txt"), "from pr\n").unwrap();
    run_git(&repo, &["add", "pr-file.txt"]);
    run_git(&repo, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "pr work"]);
    let pr_oid = run_git(&repo, &["rev-parse", "HEAD"]);
    run_git(&repo, &["push", "-q", "origin", "HEAD:refs/pull/7/head"]);
    run_git(&repo, &["checkout", "-q", "main"]);
    // Make `origin` look like GitHub while a `git` shim redirects `fetch` to our local bare repo.
    run_git(&repo, &["remote", "set-url", "origin", "https://github.com/owner/repo.git"]);
    let real_git = tempest_core::config::PathResolver::default().resolve("git", None).unwrap();
    let git_shim = root.join("git-shim");
    std::fs::write(
        &git_shim,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"fetch\" ]; then\n  exec '{}' -c 'url.{}.insteadOf=https://github.com/owner/repo.git' \"$@\"\nelse\n  exec '{}' \"$@\"\nfi\n",
            real_git.display(),
            bare.display(),
            real_git.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&git_shim, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Stand-in `gh` returning PR #7 and Issue #42 metadata.
    let gh = root.join("gh");
    std::fs::write(
        &gh,
        format!(
            r#"#!/bin/sh
if [ "$1" = "pr" ] && [ "$2" = "view" ]; then
  echo '{{"title":"Add health check","headRefName":"pr-head","headRefOid":"{pr_oid}","url":"https://github.com/owner/repo/pull/7","isCrossRepository":false}}'
  exit 0
fi
if [ "$1" = "issue" ] && [ "$2" = "view" ]; then
  echo '{{"number":42,"title":"Fix login timeout","body":"Times out after 5s","url":"https://github.com/owner/repo/issues/42","state":"OPEN","author":{{"login":"alice"}},"labels":[{{"name":"bug"}}]}}'
  exit 0
fi
echo "unexpected gh args: $*" >&2
exit 1
"#
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

    let worktrees_root = root.join("worktrees");
    let data = root.join("data");
    let config = serde_json::json!({
        "worktreeRoot": worktrees_root,
        "gitPath": git_shim,
        "ghPath": gh,
        "claudePath": root.join("fake-agent"),
        "claudeArgs": [],
    });
    std::fs::write(data.join("config.json"), config.to_string()).unwrap();

    // Configure a repository prepare script that writes a sentinel file.
    // Noninteractive PR checkouts (CLI and MCP) must skip it so untrusted PR
    // code is never auto-executed.
    let prepare_sentinel = root.join("prepare-ran");
    let mut ctrl = scratch.control(None);
    let registered_repo_path = ctrl.manager().repos()[0].path.clone();
    ctrl.manager()
        .save_repo_settings(
            &registered_repo_path,
            &tempest_core::config::RepoSettings {
                prepare_script: format!("touch '{}'", prepare_sentinel.display()),
                ..Default::default()
            },
        )
        .unwrap();

    // 1a. End-to-end CLI dispatch (`tempest worktree create --from-pr 7 --json`).
    let mut cli_out = Vec::new();
    let mut cli_err = Vec::new();
    let mut cli_in: &[u8] = &[];
    let mut cli_io =
        tempest_control::cli::Io { out: &mut cli_out, err: &mut cli_err, stdin: &mut cli_in };
    let mut cli_connect = || Ok(scratch.control(None));
    let cli_args: Vec<String> =
        ["worktree", "create", "--from-pr", "7", "--json"].into_iter().map(str::to_owned).collect();
    let exit_code = tempest_control::cli::run(&cli_args, &mut cli_io, &mut cli_connect);
    assert_eq!(
        exit_code,
        0,
        "CLI worktree create --from-pr failed: {}",
        String::from_utf8_lossy(&cli_err)
    );
    let cli_json: serde_json::Value = serde_json::from_slice(&cli_out).unwrap();
    assert_eq!(cli_json["worktree"]["name"], "pr-7-add-health-check");
    assert_eq!(cli_json["prUrl"], "https://github.com/owner/repo/pull/7");
    assert_eq!(cli_json["prepareScriptSkipped"], serde_json::Value::Bool(true));
    assert!(!prepare_sentinel.exists(), "CLI --from-pr must not run prepare_script");
    let pr_wt_path = cli_json["worktree"]["path"].as_str().unwrap();
    assert!(Path::new(pr_wt_path).join("pr-file.txt").exists());
    assert_eq!(
        std::fs::read_to_string(Path::new(pr_wt_path).join(".env")).unwrap(),
        "SECRET=demo\n"
    );
    assert_eq!(cli_json["worktreeInclude"]["copied"], serde_json::json!([".env"]));

    // 1b. MCP path: archive the first PR worktree (and its local branch), then
    //     create via MCP `create_worktree` and verify prepare sentinel stays untouched.
    let repo_id = ctrl.manager().repos()[0].id.clone();
    let pr_wt_id = ctrl
        .manager()
        .refresh_worktrees(&repo_id)
        .into_iter()
        .find(|w| w.name == "pr-7-add-health-check")
        .unwrap()
        .id;
    ctrl.manager().archive_worktree(&pr_wt_id, true).unwrap();
    let pages = root.join("mcp-pages");
    let mut mcp_out = Vec::new();
    let mut connect = || Ok(scratch.control(None));
    let mut server = tempest_control::mcp::Server {
        config: None,
        pages: &pages,
        host_machine: None,
        connect: &mut connect,
    };
    let req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "create_worktree",
            "arguments": { "from_pr": "7" }
        }
    });
    server.serve(format!("{req}\n").as_bytes(), &mut mcp_out).unwrap();
    let mcp_reply: serde_json::Value = serde_json::from_slice(&mcp_out).unwrap();
    assert!(
        mcp_reply["result"]["isError"] != serde_json::Value::Bool(true),
        "MCP create_worktree failed: {mcp_reply}"
    );
    let mcp_text = mcp_reply["result"]["content"][0]["text"].as_str().unwrap_or_default();
    let mcp_json: serde_json::Value = serde_json::from_str(mcp_text).unwrap();
    assert_eq!(
        mcp_json["prepareScriptSkipped"],
        serde_json::Value::Bool(true),
        "MCP reply should report prepareScriptSkipped: {mcp_text}"
    );
    assert!(!prepare_sentinel.exists(), "MCP create_worktree from_pr must not run prepare_script");

    // 2. Create from Issue #42, verify branch name, prepare script DOES run for
    //    local base branch, issue link persisted, and `.env` copied.
    let mut ctrl = scratch.control(None);
    let issue_created = ctrl
        .create_worktree(tempest_control::types::CreateWorktreeParams {
            from_issue: Some("https://github.com/owner/repo/issues/42".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(!issue_created.prepare_script_skipped);
    assert!(
        prepare_sentinel.exists(),
        "issue worktree starts from trusted local base and runs prepare"
    );
    assert_eq!(issue_created.worktree.name, "issue-42-fix-login-timeout");
    assert_eq!(
        run_git(Path::new(&issue_created.worktree.path), &["rev-parse", "--abbrev-ref", "HEAD"]),
        "issue-42-fix-login-timeout"
    );
    assert_eq!(
        std::fs::read_to_string(Path::new(&issue_created.worktree.path).join(".env")).unwrap(),
        "SECRET=demo\n"
    );
    let linked = issue_created.issue.as_ref().expect("issue linked");
    assert_eq!(linked.number, 42);
    assert_eq!(linked.title, "Fix login timeout");
    let store = tempest_core::issue::IssueLinkStore::load(&Paths::new(&data));
    assert_eq!(store.get(&issue_created.worktree.path), Some(linked));
}
