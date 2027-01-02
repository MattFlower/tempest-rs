//! Agent control against a scratch herdr-core, with a stand-in agent: a
//! shell script that reports its status the way an agent's hooks would.
//! Skipped when `hc` is not installed.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tempest_control::service::{Caller, Control, HostContext};
use tempest_control::types::{
    ActivityLabel, AgentKind, BusyTab, ControlError, CreateWorktreeParams, Delivery, ExitCode,
    FanOutParams, LaunchAgentParams, SendMessageParams, WaitStatus, WaitTarget,
};
use tempest_core::archive_request::{
    ArchiveAnswer, ArchiveRequest, ArchiveVerdict, from_label, to_label,
};
use tempest_core::config::Paths;
use tempest_hc::{HcClient, ScratchCore, Spoilt, find_hc};

/// Reads lines as prompts. Each is a short turn; one containing "ask"
/// stops at a permission prompt until it is answered.
const FAKE_AGENT: &str = r#"#!/bin/sh
status() { printf '\033]7501;state=%s:app=claude\033\\' "$1"; }
status idle
while IFS= read -r line; do
  status working
  sleep 0.05
  case "$line" in
    *ask*)
      status blocked:kind=permission
      IFS= read -r answer
      echo "answered: $answer"
      status working
      sleep 0.05
      ;;
  esac
  printf '\033[32mgot:\033[0m %s\n' "$line"
  status idle
done
"#;

/// Takes what is typed and never says what it is doing, as an agent without
/// hooks.
const SILENT_AGENT: &str = "#!/bin/sh\nexec cat\n";

struct Scratch {
    socket: PathBuf,
    client: HcClient,
    // Before `dir`, so the core is stopped before its directory goes.
    _core: ScratchCore,
    dir: tempfile::TempDir,
}

impl Scratch {
    fn start() -> Option<Scratch> {
        let hc = find_hc(&std::env::var("PATH").unwrap_or_default())?;
        let dir = tempfile::Builder::new().prefix("tc").tempdir_in("/tmp").unwrap();
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let number = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let session = format!("tc-{}-{number}", std::process::id());
        let core = ScratchCore::start(&hc, &session, dir.path()).unwrap();
        let socket = core.socket();
        let client = core.connect().unwrap();

        // A data directory whose "claude" and "codex" are the stand-in, and
        // one repository to launch into.
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let agent = dir.path().join("fake-agent");
        std::fs::write(&agent, FAKE_AGENT).unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = serde_json::json!({
            "claudePath": agent, "codexPath": agent, "claudeArgs": [], "codexArgs": [],
            // Its real path, by which git lists what is in it.
            "worktreeRoot": dir.path().canonicalize().unwrap().join("worktrees"),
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

        let scratch = Scratch { socket, client, _core: core, dir };
        scratch.control(None).manager().add_repo(&repo.to_string_lossy()).unwrap();
        Some(scratch)
    }

    fn repo(&self) -> String {
        self.dir.path().join("repo").canonicalize().unwrap().to_string_lossy().into_owned()
    }

    /// A caller: an agent tab when `agent_id` is given, else a plain shell
    /// in the repository.
    fn control(&self, agent_id: Option<&str>) -> Control {
        self.control_through(&self.socket, agent_id)
    }

    fn control_through(&self, socket: &Path, agent_id: Option<&str>) -> Control {
        let caller = Caller {
            agent_id: agent_id.map(str::to_owned),
            worktree_path: None,
            cwd: self.repo(),
            hc_terminal: None,
            host: None,
        };
        let client = HcClient::connect_socket(socket).unwrap();
        let mut control = Control::new(client, Paths::new(self.dir.path().join("data")), caller);
        control.wait_slice = Duration::from_secs(2);
        control.poll = Duration::from_millis(15);
        control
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
    let output = shell.read(&first, 50, false).unwrap();
    assert!(output.text.contains("got: hello there"), "{}", output.text);
    assert!(output.running);
    // --raw keeps the colours, written back as tempest2's xterm writes them.
    let raw = shell.read(&first, 50, true).unwrap();
    assert!(raw.text.contains("\x1b[0;32mgot:\x1b[0m hello there"), "{:?}", raw.text);
    assert_eq!(raw.text, raw.lines.join("\n"));
    assert_eq!(shell.read(&first, 1, true).unwrap().lines.len(), 1);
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
    assert!(shell.read(&first, 50, false).unwrap().text.contains("answered: y"));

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
    let seen = as_first.read(&second, 50, false).unwrap().text;
    assert!(seen.contains(&format!("[Tempest message from claude agent {first}")), "{seen}");

    // The second replies while the first waits for a message from it.
    let replier = {
        let mut as_second = scratch.control(Some(&second));
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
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
        shell.wait(&second, WaitTarget::Exit, Some(Duration::from_millis(150))).unwrap();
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
        self.read(id, 1, false).unwrap_err().code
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
    std::fs::write(scratch.dir.path().join("fake-agent"), SILENT_AGENT).unwrap();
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
fn worktrees_are_given_titles_and_the_users_own_is_kept() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    // An agent creates a worktree with a title, and it is listed with it.
    let mut agent = scratch.control(Some("agent-1"));
    let created = agent
        .create_worktree(CreateWorktreeParams {
            name: "fix-login".into(),
            title: Some("  Fix login\nredirect loop ".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(created.worktree.title.as_deref(), Some("Fix login redirect loop"));
    let title_of = |control: &mut Control, name: &str| {
        let listed = control.worktrees(None).unwrap();
        listed.into_iter().find(|worktree| worktree.name == name).unwrap().title
    };
    assert_eq!(title_of(&mut agent, "fix-login").as_deref(), Some("Fix login redirect loop"));

    // With no worktree named, the caller's own (here the repository's) is titled.
    let set = agent.set_worktree_title(None, Some("Release chores")).unwrap();
    assert!(set.changed);
    assert_eq!(
        (set.worktree.name.as_str(), set.worktree.title.as_deref()),
        ("default", Some("Release chores"))
    );

    // The user's own title, given from a plain shell, is not an agent's to replace.
    let mut shell = scratch.control(None);
    assert!(shell.set_worktree_title(Some("fix-login"), Some("Mine")).unwrap().changed);
    let kept = agent.set_worktree_title(Some("fix-login"), Some("Agent's idea")).unwrap();
    assert!(!kept.changed);
    assert_eq!(kept.worktree.title.as_deref(), Some("Mine"));
    assert!(kept.note.unwrap().contains("Mine"));
    // Until the user takes it away.
    // Serving MCP counts as an agent even without TEMPEST_AGENT_ID, which
    // Codex does not pass to the servers it starts.
    let mut codex = scratch.control(None);
    codex.serving_agent = true;
    assert!(!codex.set_worktree_title(Some("fix-login"), Some("Codex's idea")).unwrap().changed);
    assert_eq!(shell.set_worktree_title(Some("fix-login"), None).unwrap().worktree.title, None);
    assert!(agent.set_worktree_title(Some("fix-login"), Some("Agent's idea")).unwrap().changed);
    assert!(
        !agent.set_worktree_title(Some("fix-login"), Some("Agent's idea")).unwrap().changed,
        "the same title again is no change"
    );
    // Each command is a process of its own, and reads the titles afresh.
    assert_eq!(title_of(&mut scratch.control(None), "fix-login").as_deref(), Some("Agent's idea"));

    assert_eq!(
        code(agent.set_worktree_title(Some("nowhere"), Some("x")).unwrap_err()),
        "workspace_not_found"
    );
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
        std::thread::sleep(Duration::from_millis(20));
    }
    let text = loop {
        let text = shell.read(&pastes, 20, false).unwrap().text;
        if text.contains("^[[201~") || Instant::now() > deadline {
            break text;
        }
        std::thread::sleep(Duration::from_millis(20));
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

/// Codex passes on only what it is told to, and is told by name.
#[test]
fn codex_on_a_host_passes_its_browser_token_to_tempest() {
    let name = tempest_core::browser::protocol::BROWSER_TOKEN_ENV;
    let toml = tempest_core::agents::codex_host_mcp_server_toml(Path::new("/t"), []);
    assert!(toml.contains(&format!("\"{name}\"")), "{toml}");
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
        control.poll = Duration::from_millis(15);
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
    // What an agent there would run with cannot be checked, from there or here.
    let checked = |worktree: Option<String>| LaunchAgentParams {
        agent: Some(AgentKind::Claude),
        worktree,
        refuse_bypass: true,
        ..Default::default()
    };
    let there = format!("ssh://buildbox{folder}");
    assert_eq!(code(host.launch(checked(None)).unwrap_err()), "unsupported_on_host");
    let mut here = scratch.control(None);
    assert_eq!(code(here.launch(checked(Some(there.clone()))).unwrap_err()), "unsupported_on_host");
    assert_eq!(
        code(here.launch_in_host_worktree(&there, checked(None), &|_: &str| Ok(())).unwrap_err()),
        "unsupported_on_host"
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
    let out = as_first.read("host-agent-2", 50, false).unwrap();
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
    assert_eq!(code(disabled.read("host-agent-2", 10, false).unwrap_err()), "tool_disabled");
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
        "#!/bin/sh\nprintf 'ARGS:%s\\nBTOK:<%s>\\n' \"$*\" \"${TEMPEST_BROWSER_TOKEN:-}\"\nwhile IFS= read -r line; do printf 'got: %s\\n' \"$line\"; done\n",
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
        vibe: None,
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
        if let Ok(read) = launcher_ctrl.read(&launched.id, 50, false)
            && read.text.contains("ARGS:")
        {
            seen_args = read.text;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(seen_args.contains("ARGS:"), "fake claude on host never printed ARGS: {seen_args:?}");
    assert!(
        seen_args.contains("BTOK:<>"),
        "launch_on_host must never copy parent TEMPEST_BROWSER_TOKEN into child: {seen_args:?}"
    );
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
        if let Ok(read) = launcher_ctrl.read(&agy_launched.id, 50, false)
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
    // Stops the core however the test ends.
    let _far_core = ScratchCore::watch_far(&hc_bin, &far_name, far_root.path(), &scratch._core);
    let started_far = std::process::Command::new(&hc_bin)
        .args(["server", "start"])
        .env("HC_SESSION", &far_name)
        .env("XDG_STATE_HOME", far_root.path())
        .env_remove("XDG_RUNTIME_DIR")
        .env("HC_SOCKET", tempest_hc::scratch_socket(far_root.path(), &far_name))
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
            "unset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\nXDG_STATE_HOME={} HC_SOCKET={} exec sh -c \"$1\"\n",
            far_root.path().display(),
            tempest_hc::scratch_socket(far_root.path(), &far_name).display(),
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
    assert!(launcher_ctrl.read("thirdbox-agent", 10, false).is_err());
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
        if let Ok(read) = local_ctrl.read(dup_id, 50, false)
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
    // Stops the core however the test ends.
    let _fourth_core =
        ScratchCore::watch_far(&hc_bin, &fourth_name, fourth_root.path(), &scratch._core);
    let started_fourth = std::process::Command::new(&hc_bin)
        .args(["server", "start"])
        .env("HC_SESSION", &fourth_name)
        .env("XDG_STATE_HOME", fourth_root.path())
        .env_remove("XDG_RUNTIME_DIR")
        .env("HC_SOCKET", tempest_hc::scratch_socket(fourth_root.path(), &fourth_name))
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
            "unset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\nXDG_STATE_HOME={} HC_SOCKET={} exec sh -c \"$1\"\n",
            fourth_root.path().display(),
            tempest_hc::scratch_socket(fourth_root.path(), &fourth_name).display(),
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
fn cli_fan_out_creates_worktrees_runs_prepare_launches_agents_and_enforces_caps() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };

    // Configure a prepare script and a dedicated worktree root inside the scratch dir.
    let worktrees_root = scratch.dir.path().join("worktrees");
    let data = scratch.dir.path().join("data");
    let agent = scratch.dir.path().join("fake-agent");
    // Record argv into a file in each worktree so we can verify model, effort, and prompt.
    let probe_agent = r#"#!/bin/sh
printf '%s\n' "$@" > .launched-args.tmp && mv .launched-args.tmp .launched-args
printf '\033]7501;state=working:app=claude\033\\'
sleep 30
"#;
    std::fs::write(&agent, probe_agent).unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
    let config = serde_json::json!({
        "worktreeRoot": worktrees_root,
        "claudePath": agent,
        "codexPath": agent,
        "claudeArgs": [],
        "codexArgs": [],
        "maxConcurrentAgents": 4,
    });
    std::fs::write(data.join("config.json"), config.to_string()).unwrap();

    let mut setup_ctrl = scratch.control(None);
    let repo_path = setup_ctrl.manager().repos()[0].path.clone();
    let mut settings = setup_ctrl.manager().repo_settings(&repo_path);
    settings.prepare_script = "echo prepared > .prepared-marker".to_owned();
    setup_ctrl.manager().save_repo_settings(&repo_path, &settings).unwrap();

    // Configure `.worktreeinclude` with one ignored file (`.env`) and one refused pattern.
    let repo_dir = Path::new(&repo_path);
    std::fs::write(repo_dir.join(".gitignore"), ".env\n.prepared-marker\n.launched-args\n")
        .unwrap();
    std::fs::write(repo_dir.join(".worktreeinclude"), ".env\n../escape.txt\n").unwrap();
    for args in
        [&["add", ".gitignore", ".worktreeinclude"][..], &["commit", "-q", "-m", "include"][..]]
    {
        let status =
            std::process::Command::new("git").args(args).current_dir(repo_dir).status().unwrap();
        assert!(status.success());
    }
    std::fs::write(repo_dir.join(".env"), "TOKEN=demo\n").unwrap();

    // Helper to run the `tempest` CLI entry point against this scratch core.
    let run_cli = |args: &[&str]| -> (i32, String, String) {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut stdin = &[][..];
        let mut io = tempest_control::cli::Io { out: &mut out, err: &mut err, stdin: &mut stdin };
        let mut connect = || Ok(scratch.control(None));
        let code = tempest_control::cli::run(&owned, &mut io, &mut connect);
        (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    };

    // Fewer than 2 contestants is refused.
    let (exit, out, _) =
        run_cli(&["run", "fan-out", "--prompt", "Fix bug", "--agent", "claude", "--json"]);
    assert_eq!(exit, 1);
    let err_json: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(err_json["code"], "too_few_contestants");

    // More than 5 contestants is refused.
    let (exit, out, _) = run_cli(&[
        "run", "fan-out", "--prompt", "Fix bug", "--agent", "claude", "--agent", "codex",
        "--agent", "claude", "--agent", "codex", "--agent", "claude", "--agent", "codex", "--json",
    ]);
    assert_eq!(exit, 1);
    let err_json: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(err_json["code"], "too_many_contestants");

    // Start a real 3-contestant fan-out (including same kind twice with different models).
    let (exit, out, err) = run_cli(&[
        "run",
        "fan-out",
        "--prompt",
        "Implement dark mode",
        "--name",
        "dark-mode",
        "--base",
        "trunk",
        "--agent",
        "claude:opus:high",
        "--agent",
        "claude:sonnet",
        "--agent",
        "codex:gpt-5.3-codex:medium",
        "--json",
    ]);
    assert_eq!(exit, 0, "stderr: {err}\nstdout: {out}");
    let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(parsed["ok"], true);
    let run_id = parsed["run"]["id"].as_str().unwrap().to_owned();
    let base_commit = parsed["run"]["baseCommit"].as_str().unwrap().to_owned();
    let contestants = parsed["run"]["contestants"].as_array().unwrap();
    assert_eq!(contestants.len(), 3);

    // Every contestant got its own worktree at the exact same base commit, ran prepare, and launched.
    for c in contestants {
        let wt_path = Path::new(c["worktreePath"].as_str().unwrap());
        assert!(wt_path.is_dir(), "worktree should exist: {}", wt_path.display());
        assert!(wt_path.join(".prepared-marker").is_file(), "prepare script must run");
        assert!(c["agentId"].as_str().is_some(), "agent id must be recorded");
        assert!(c["launchError"].is_null());
        let head = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(wt_path)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(head.stdout).unwrap().trim(), base_commit);
    }

    // Verify the stand-in agents actually received the prompt, model, and effort flags.
    let wt0 = Path::new(contestants[0]["worktreePath"].as_str().unwrap());
    let deadline = Instant::now() + Duration::from_secs(10);
    while !wt0.join(".launched-args").is_file() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let args0 = std::fs::read_to_string(wt0.join(".launched-args")).unwrap();
    assert!(args0.contains("--model\nopus"), "{args0}");
    assert!(args0.contains("--effort\nhigh"), "{args0}");
    assert!(args0.contains("Implement dark mode"), "{args0}");

    // Global cap (4): 3 agents already working, requesting 2 more -> refused!
    // (Idle agents would not count: see `counts_toward_agent_cap`.)
    let (exit, out, _) = run_cli(&[
        "run",
        "fan-out",
        "--prompt",
        "Another task",
        "--agent",
        "claude",
        "--agent",
        "codex",
        "--json",
    ]);
    assert_eq!(exit, 1);
    let cap_err: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(cap_err["code"], "agent_cap_exceeded");

    // `tempest run list` and `tempest run show` find the recorded run.
    let (exit, list_out, _) = run_cli(&["run", "list", "--json"]);
    assert_eq!(exit, 0);
    let list_json: serde_json::Value = serde_json::from_str(&list_out).unwrap();
    assert_eq!(list_json["runs"].as_array().unwrap().len(), 1);

    let (exit, show_out, _) = run_cli(&["run", "show", &run_id, "--json"]);
    assert_eq!(exit, 0);
    let show_json: serde_json::Value = serde_json::from_str(&show_out).unwrap();
    assert_eq!(show_json["run"]["name"], "dark-mode");
    assert_eq!(show_json["run"]["contestants"][0]["worktreeInclude"]["copied"][0], ".env");
    assert!(
        show_json["run"]["contestants"][0]["worktreeInclude"]["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["path"].as_str() == Some("../escape.txt")),
        "skipped entry missing in run show --json: {show_json}"
    );

    let (exit, show_text, _) = run_cli(&["run", "show", &run_id]);
    assert_eq!(exit, 0);
    assert!(show_text.contains(".worktreeinclude:"), "show_text={show_text}");
    assert!(show_text.contains("copied 1 (.env)"), "show_text={show_text}");
    assert!(show_text.contains("../escape.txt"), "show_text={show_text}");

    // SSH host context refuses fan-out clearly.
    let host_caller = Caller {
        agent_id: None,
        worktree_path: Some("ssh://buildbox/srv/app".into()),
        cwd: "/srv/app".into(),
        hc_terminal: None,
        host: Some(tempest_control::service::HostContext {
            machine: "buildbox".into(),
            folder: "/srv/app".into(),
        }),
    };
    let mut host_ctrl = Control::new(
        HcClient::connect_socket(&scratch.socket).unwrap(),
        Paths::new(data),
        host_caller,
    );
    let host_err = host_ctrl
        .fan_out(tempest_control::types::FanOutParams {
            prompt: "hi".into(),
            contestants: tempest_core::fan_out::ContestantSpec::defaults(),
            base: tempest_core::vcs::BaseSpec::Trunk,
            name: None,
            repo: None,
            from_agent_id: None,
            no_header: false,
            place: None,
        })
        .unwrap_err();
    assert_eq!(code(host_err), "unsupported_on_host");
    assert_eq!(code(host_ctrl.fan_out_runs(None).unwrap_err()), "unsupported_on_host");
    assert_eq!(code(host_ctrl.fan_out_run(&run_id).unwrap_err()), "unsupported_on_host");

    // Legacy SSH path-only caller (worktree_path starts with ssh://, host: None)
    // must also be refused across fan_out, run list, and run show.
    let path_only_host = Caller {
        agent_id: None,
        worktree_path: Some("ssh://buildbox/srv/app".into()),
        cwd: "/srv/app".into(),
        hc_terminal: None,
        host: None,
    };
    let mut path_host_ctrl = Control::new(
        HcClient::connect_socket(&scratch.socket).unwrap(),
        Paths::new(scratch.dir.path().join("data")),
        path_only_host,
    );
    assert_eq!(code(path_host_ctrl.fan_out_runs(None).unwrap_err()), "unsupported_on_host");
    assert_eq!(code(path_host_ctrl.fan_out_run(&run_id).unwrap_err()), "unsupported_on_host");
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
        browser: None,
        reviews: None,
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

    // 3. Create from Linear issue TEM-9 through the stand-in Linear: the
    //    worktree is named from its identifier and the branch is Linear's.
    let linear = tempest_linear::fake::FakeLinear::start();
    linear.accept_api_key("lin_api_test");
    linear.add_issue(tempest_linear::fake::issue_json(
        "TEM-9",
        "New session from Linear Ticket",
        "Add an option.",
        "matt/tem-9-new-session",
    ));
    let store =
        tempest_linear::credentials::MemoryStore::with(tempest_linear::credentials::Saved {
            credentials: tempest_linear::Credentials::ApiKey { key: "lin_api_test".into() },
            account: None,
        });
    let auth = tempest_linear::Auth::new(std::sync::Arc::new(store), linear.endpoints.clone());
    let mut ctrl = scratch.control(None);
    ctrl.set_issue_provider(tempest_linear::LinearIssueProvider::new(
        tempest_linear::LinearClient::new(auth),
    ));
    let linear_created = ctrl
        .create_worktree(tempest_control::types::CreateWorktreeParams {
            from_issue: Some("tem-9".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(linear_created.worktree.name, "tem-9-new-session-from-linear-ticket");
    assert_eq!(
        run_git(Path::new(&linear_created.worktree.path), &["rev-parse", "--abbrev-ref", "HEAD"]),
        "matt/tem-9-new-session"
    );
    let linked = linear_created.issue.as_ref().expect("Linear issue linked");
    assert_eq!(linked.label(), "TEM-9");
    assert_eq!(linked.source, tempest_core::issue::IssueSource::Linear);
    assert_eq!(linear.issue_state("TEM-9").as_deref(), Some("In Progress"));

    // 3b. ptrack has a TEM-9 of its own. Named, or alone once the repository
    //     chose ptrack, that is the one, and only it moves.
    let ptrack = tempest_linear::fake::FakeLinear::start_ptrack();
    ptrack.accept_ptrack_key("ptk_test", &["read", "issues:create"]);
    ptrack.add_issue(tempest_linear::fake::ptrack_issue_json(
        "TEM-9",
        "Another issue",
        "From ptrack.",
        "matt/tem-9-another",
    ));
    ptrack.add_issue(tempest_linear::fake::ptrack_issue_json("TEM-10", "One more", "", ""));
    let client = tempest_linear::LinearClient::new(tempest_linear::Auth::ptrack(
        std::sync::Arc::new(tempest_linear::credentials::MemoryStore::default()),
    ));
    client.connect_ptrack(&ptrack.address(), "ptk_test").unwrap();
    ctrl.set_issue_provider(tempest_linear::LinearIssueProvider::new(client));
    linear.set_issue_state("TEM-9", "Todo");
    let ptrack_created = ctrl
        .create_worktree(tempest_control::types::CreateWorktreeParams {
            from_issue: Some("ptrack:TEM-9".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(ptrack_created.worktree.name, "tem-9-another-issue");
    let linked = ptrack_created.issue.as_ref().expect("ptrack issue linked");
    assert_eq!(linked.source, tempest_core::issue::IssueSource::Ptrack);
    assert_eq!(linked.url, format!("{}/issue/TEM-9", ptrack.address()));
    assert_eq!(ptrack.issue_state("TEM-9").as_deref(), Some("In Progress"));
    assert_eq!(linear.issue_state("TEM-9").as_deref(), Some("Todo"));

    let repo_path = ctrl.manager().repos()[0].path.clone();
    let mut settings = ctrl.manager().repo_settings(&repo_path);
    settings.issue_tracker = Some(tempest_core::config::IssueTracker::Ptrack);
    settings.ptrack = Some(tempest_core::config::LinearRepoConfig {
        in_progress_status: Some("In Review".into()),
        ..Default::default()
    });
    ctrl.manager().save_repo_settings(&repo_path, &settings).unwrap();
    let alone = ctrl
        .create_worktree(tempest_control::types::CreateWorktreeParams {
            from_issue: Some("tem-10".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(alone.issue.unwrap().source, tempest_core::issue::IssueSource::Ptrack);
    assert_eq!(ptrack.issue_state("TEM-10").as_deref(), Some("In Review"));
    settings.issue_tracker = None;
    settings.ptrack = None;
    ctrl.manager().save_repo_settings(&repo_path, &settings).unwrap();

    // 4. Create from Linear issue TEM-39 through Claude JSON mode (no API key
    //    or OAuth token): fetches the issue and moves it to In Progress via Claude.
    let moved_via_claude = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let moved_flag = moved_via_claude.clone();
    let claude_runner = std::sync::Arc::new(tempest_linear::claude::ScriptedClaudeRunner::new(
        move |inv| {
            let issue_core = |state_id: &str, state_name: &str, state_type: &str| {
                serde_json::json!({
                    "summary": {
                        "id": "uuid-tem-39",
                        "identifier": "TEM-39",
                        "number": 39,
                        "title": "Claude as a Linear Data Mule",
                        "url": "https://linear.app/acme/issue/TEM-39/claude-data-mule",
                        "updatedAt": "2026-12-08T12:00:00Z",
                        "priority": 2,
                        "state": { "id": state_id, "name": state_name, "type": state_type },
                        "team": { "id": "team-1", "key": "TEM", "name": "Tempest" },
                        "assigneeName": "Matt",
                        "creatorName": "Matt",
                        "labels": []
                    },
                    "description": "Use Claude JSON mode.",
                    "branchName": "matt/tem-39-claude-data-mule"
                })
            };
            if inv.stdin.contains("Fetch the Linear issue identified by `issueId`") {
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "found": true,
                    "issue": issue_core("st-todo", "Todo", "unstarted")
                })))
            } else if inv.stdin.contains("Fetch the comments on the Linear issue") {
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "comments": [],
                    "truncated": false
                })))
            } else if inv.stdin.contains("Read-only lookup: fetch the Linear issue") {
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "found": true,
                    "issue": issue_core("st-todo", "Todo", "unstarted"),
                    "teamStates": [
                        { "id": "st-todo", "name": "Todo", "type": "unstarted", "position": 1.0 },
                        { "id": "st-prog", "name": "In Progress", "type": "started", "position": 2.0 }
                    ],
                    "attachments": []
                })))
            } else if inv.stdin.contains("Update the Linear issue identified by `issueId`") {
                moved_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "issue": issue_core("st-prog", "In Progress", "started")
                })))
            } else {
                panic!("unexpected claude prompt: {}", inv.stdin);
            }
        },
    ));
    let claude_store =
        tempest_linear::credentials::MemoryStore::with(tempest_linear::credentials::Saved {
            credentials: tempest_linear::Credentials::Claude { mcp_server: None },
            account: None,
        });
    let claude_auth = tempest_linear::Auth::new(
        std::sync::Arc::new(claude_store),
        tempest_linear::Endpoints::at("http://127.0.0.1:9"),
    );
    ctrl.set_issue_provider(tempest_linear::LinearIssueProvider::new(
        tempest_linear::LinearClient::with_claude_runner(claude_auth, claude_runner),
    ));
    let claude_created = ctrl
        .create_worktree(tempest_control::types::CreateWorktreeParams {
            from_issue: Some("tem-39".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(claude_created.worktree.name, "tem-39-claude-as-a-linear-data-mule");
    assert_eq!(
        run_git(Path::new(&claude_created.worktree.path), &["rev-parse", "--abbrev-ref", "HEAD"]),
        "matt/tem-39-claude-data-mule"
    );
    let claude_linked = claude_created.issue.as_ref().expect("Linear issue linked via Claude");
    assert_eq!(claude_linked.label(), "TEM-39");
    assert!(
        moved_via_claude.load(std::sync::atomic::Ordering::SeqCst),
        "TEM-39 should be moved to In Progress via Claude"
    );
}

#[test]
fn an_agent_started_on_an_issue_gets_its_images() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let given = scratch.dir.path().join("given");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{0}.tmp'\nmv '{0}.tmp' '{0}'\nexec sleep 60\n",
        given.display()
    );
    scratch.use_agent("claude", &script);
    let ptrack = tempest_linear::fake::FakeLinear::start_ptrack();
    ptrack.accept_ptrack_key("ptk_test", &["read", "issues:create"]);
    for (id, body) in [("PTR-1", "![image.png](/images/10cd)"), ("PTR-2", "![b](/images/10cd)")] {
        ptrack.add_issue(tempest_linear::fake::ptrack_issue_json(id, "Multi-Select", body, ""));
    }
    ptrack.add_file("/images/10cd", b"\x89PNG\r\n\x1a\n");
    let client = tempest_linear::LinearClient::new(tempest_linear::Auth::ptrack(
        std::sync::Arc::new(tempest_linear::credentials::MemoryStore::default()),
    ));
    client.connect_ptrack(&ptrack.address(), "ptk_test").unwrap();
    let mut control = scratch.control(None);
    control.set_issue_provider(tempest_linear::LinearIssueProvider::new(client));
    let created = control
        .create_worktree(CreateWorktreeParams {
            from_issue: Some("ptrack:PTR-1".into()),
            agent: Some(AgentKind::Claude),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(created.warnings, Vec::<String>::new());
    let image = format!("{}/.tempest/issue-images/image-1.png", created.worktree.path);
    assert!(Path::new(&image).is_file());
    let deadline = Instant::now() + Duration::from_secs(10);
    while !given.exists() {
        assert!(Instant::now() < deadline, "the agent was not started");
        std::thread::sleep(Duration::from_millis(20));
    }
    let given = std::fs::read_to_string(&given).unwrap();
    assert!(given.contains(&format!("- @{image} (image.png")), "{given}");

    // Without an agent to look at them, none are fetched.
    let asked = |ptrack: &tempest_linear::fake::FakeLinear| {
        ptrack.requests().iter().filter(|request| request.path.starts_with("/images/")).count()
    };
    assert_eq!(asked(&ptrack), 1);
    let alone = control
        .create_worktree(CreateWorktreeParams {
            from_issue: Some("ptrack:PTR-2".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(!Path::new(&alone.worktree.path).join(".tempest").exists());
    assert_eq!(asked(&ptrack), 1);

    // Vibe looks only at what is attached, which is not all of these.
    scratch.use_agent("vibe", "#!/bin/sh\nexec sleep 60\n");
    let body: String = (1..10).map(|n| format!("![{n}](/images/2{n})\n")).collect();
    ptrack.add_issue(tempest_linear::fake::ptrack_issue_json("PTR-3", "Many", &body, ""));
    for n in 1..10 {
        ptrack.add_file(&format!("/images/2{n}"), b"\x89PNG\r\n\x1a\n");
    }
    let vibe = control
        .create_worktree(CreateWorktreeParams {
            from_issue: Some("ptrack:PTR-3".into()),
            agent: Some(AgentKind::Vibe),
            ..Default::default()
        })
        .unwrap();
    let told = vibe.warnings.join("\n");
    assert!(told.contains("The agent did not get 1 image of ptrack issue PTR-3"), "{told}");
    assert!(told.contains("Mistral Vibe is given at most 8 images"), "{told}");
}

#[test]
fn send_with_expected_identity_routes_to_exact_remote_and_refuses_colliding_local_fallback() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let hc_bin = tempest_core::config::PathResolver::default().resolve("hc", None).unwrap();
    let far_root = tempfile::Builder::new().prefix("tcs").tempdir_in("/tmp").unwrap();
    let far_name = format!("far-send-{}", std::process::id());
    // Stops the core however the test ends.
    let _far_core = ScratchCore::watch_far(&hc_bin, &far_name, far_root.path(), &scratch._core);
    let started_far = std::process::Command::new(&hc_bin)
        .args(["server", "start"])
        .env("HC_SESSION", &far_name)
        .env("XDG_STATE_HOME", far_root.path())
        .env_remove("XDG_RUNTIME_DIR")
        .env("HC_SOCKET", tempest_hc::scratch_socket(far_root.path(), &far_name))
        .output()
        .unwrap();
    assert!(started_far.status.success());
    let far_socket =
        far_root.path().join("herdr-core").join(&far_name).join(format!("{far_name}.sock"));
    let deadline = Instant::now() + Duration::from_secs(10);
    let far_client = loop {
        match HcClient::connect_socket(&far_socket) {
            Ok(client) => break client,
            Err(error) => assert!(Instant::now() < deadline, "{error}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let link = far_root.path().join("link.sh");
    std::fs::write(
        &link,
        format!(
            "unset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\nXDG_STATE_HOME={} HC_SOCKET={} exec sh -c \"$1\"\n",
            far_root.path().display(),
            tempest_hc::scratch_socket(far_root.path(), &far_name).display(),
        ),
    )
    .unwrap();
    let far_machine = "sendbox";
    scratch
        .client
        .add_machine_via(&format!("sh {}", link.display()), far_machine, Some(&far_name))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if scratch
            .client
            .machines()
            .is_ok_and(|ms| ms.iter().any(|m| m.name == far_machine && m.is_connected()))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let dup_id = "shared-send-id";
    let local_term = scratch
        .client
        .run(tempest_hc::RunParams {
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "stty -echo; read line; echo \"LOCAL:$line\"; sleep 30".into(),
            ],
            cwd: Some("/tmp".into()),
            labels: std::collections::BTreeMap::from([
                (tempest_hc::labels::OWNER.to_owned(), "1".to_owned()),
                (tempest_hc::labels::TERMINAL.to_owned(), dup_id.to_owned()),
                (tempest_hc::labels::WORKTREE.to_owned(), "/local/repo".to_owned()),
                (tempest_hc::labels::KIND.to_owned(), "claude".to_owned()),
            ]),
            cols: 80,
            rows: 24,
            ..Default::default()
        })
        .unwrap();
    let remote_worktree = format!("ssh://{far_machine}/tmp");
    let remote_instance = "inst-far1-original";
    let remote_term = scratch
        .client
        .run(tempest_hc::RunParams {
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "stty -echo; read line; echo \"REMOTE:$line\"; sleep 30".into(),
            ],
            cwd: Some("/tmp".into()),
            labels: std::collections::BTreeMap::from([
                (tempest_hc::labels::OWNER.to_owned(), "1".to_owned()),
                (tempest_hc::labels::TERMINAL.to_owned(), dup_id.to_owned()),
                (tempest_hc::labels::WORKTREE.to_owned(), remote_worktree.clone()),
                (tempest_hc::labels::KIND.to_owned(), "claude".to_owned()),
                (tempest_hc::labels::INSTANCE.to_owned(), remote_instance.to_owned()),
            ]),
            cols: 80,
            rows: 24,
            on: Some(far_machine.into()),
            ..Default::default()
        })
        .unwrap();
    let far1_machine =
        scratch.client.machines().unwrap().into_iter().find(|m| m.name == far_machine).unwrap();

    // Seed an ambiguous pre-upgrade legacy unscoped record (matching what
    // pre-scoping builds wrote for remote sends) into `inbox/<dup_id>.jsonl`.
    // Upgraded scoped reads MUST keep ambiguous legacy records separate rather
    // than attributing them to the colliding local agent.
    let paths = Paths::new(scratch.dir.path());
    tempest_control::inbox::append(
        &paths,
        dup_id,
        &tempest_control::types::InboxMessage {
            id: "legacy-remote-msg".to_owned(),
            from_agent_id: None,
            from_kind: None,
            from_worktree_name: None,
            text: "legacy-remote-diff-batch".to_owned(),
            received_at: "2026-01-01T00:00:00.000Z".to_owned(),
            status: tempest_control::types::InboxStatus::Delivered,
            delivery_method: tempest_control::types::Delivery::Immediate,
            delivered_at: Some("2026-01-01T00:00:00.000Z".to_owned()),
        },
    )
    .unwrap();

    let mut ctrl = Control::new(scratch.client.clone(), paths.clone(), Caller::default());
    // 1. Targeted send with concrete remote identity delivers to the remote
    //    terminal instead of the colliding local terminal, AND keeps the
    //    colliding local agent's inbox completely free of BOTH the new remote
    //    batch AND the ambiguous pre-upgrade legacy remote record.
    ctrl.send(SendMessageParams {
        target_id: dup_id.to_owned(),
        message: "hello-remote".to_owned(),
        no_header: true,
        expected_address: Some(remote_term.address.clone()),
        expected_worktree: Some(remote_worktree.clone()),
        expected_kind: Some("claude".to_owned()),
        expected_machine_target: Some(far1_machine.target.clone()),
        expected_machine_id: Some(far1_machine.id.clone()),
        expected_instance: Some(remote_instance.to_owned()),
        expected_created_ms: Some(remote_term.created_ms),
        ..Default::default()
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let out = scratch.client.read(&remote_term.address, 20).unwrap_or_default();
        if out.contains("REMOTE:hello-remote") {
            break;
        }
        assert!(Instant::now() < deadline, "remote never received message: {out:?}");
        std::thread::sleep(Duration::from_millis(25));
    }
    let local_out = scratch.client.read(&local_term.address, 20).unwrap_or_default();
    assert!(
        !local_out.contains("hello-remote"),
        "colliding local terminal must never receive remote-targeted message: {local_out:?}"
    );
    let local_inbox = ctrl.messages(Some(dup_id), None, false).unwrap();
    assert!(
        !local_inbox.messages.iter().any(|m| m.text.contains("legacy-remote-diff-batch")),
        "ambiguous pre-upgrade legacy remote record must not be attributed to local agent: {:?}",
        local_inbox.messages
    );
    assert!(
        !local_inbox.messages.iter().any(|m| m.text.contains("hello-remote")),
        "colliding local agent inbox must never contain remote-targeted batch: {:?}",
        local_inbox.messages
    );
    // Legacy unscoped file remains preserved separately via `inbox::read`.
    assert!(
        tempest_control::inbox::read(&paths, dup_id)
            .iter()
            .any(|m| m.text == "legacy-remote-diff-batch"),
        "legacy unscoped record must remain intact separately"
    );

    // 2. Once the original remote terminal exits on the original host (while
    //    the colliding local terminal is still live), targeted send MUST fail
    //    closed with `agent_not_running` instead of falling back to local.
    scratch.client.kill(&remote_term.address).unwrap();
    let err = ctrl
        .send(SendMessageParams {
            target_id: dup_id.to_owned(),
            message: "must-not-hit-local".to_owned(),
            no_header: true,
            expected_address: Some(remote_term.address.clone()),
            expected_worktree: Some(remote_worktree.clone()),
            expected_kind: Some("claude".to_owned()),
            expected_machine_target: Some(far1_machine.target.clone()),
            expected_machine_id: Some(far1_machine.id.clone()),
            expected_instance: Some(remote_instance.to_owned()),
            expected_created_ms: Some(remote_term.created_ms),
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(err.code, "agent_not_running", "unexpected error: {err:?}");
    std::thread::sleep(Duration::from_millis(100));
    let local_out = scratch.client.read(&local_term.address, 20).unwrap_or_default();
    assert!(
        !local_out.contains("must-not-hit-local"),
        "fallback to colliding local terminal must never happen: {local_out:?}"
    );

    // 3. Same-address, same-label host replacement after recipient selection:
    //    rebind `sendbox` to a second remote core `far2` and create a decoy
    //    terminal with the EXACT SAME short address and identical labels.
    //    Targeted send must fail closed and deliver ZERO bytes to `far2`.
    let far2_root = tempfile::Builder::new().prefix("tc2").tempdir_in("/tmp").unwrap();
    let far2_name = format!("far2-send-{}", std::process::id());
    // Stops the core however the test ends.
    let _far2_core = ScratchCore::watch_far(&hc_bin, &far2_name, far2_root.path(), &scratch._core);
    let started_far2 = std::process::Command::new(&hc_bin)
        .args(["server", "start"])
        .env("HC_SESSION", &far2_name)
        .env("XDG_STATE_HOME", far2_root.path())
        .env_remove("XDG_RUNTIME_DIR")
        .env("HC_SOCKET", tempest_hc::scratch_socket(far2_root.path(), &far2_name))
        .output()
        .unwrap();
    assert!(started_far2.status.success());
    let far2_socket =
        far2_root.path().join("herdr-core").join(&far2_name).join(format!("{far2_name}.sock"));
    let deadline = Instant::now() + Duration::from_secs(10);
    let far2_client = loop {
        match HcClient::connect_socket(&far2_socket) {
            Ok(client) => break client,
            Err(error) => assert!(Instant::now() < deadline, "{error}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let link2 = far2_root.path().join("link.sh");
    std::fs::write(
        &link2,
        format!(
            "unset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\nXDG_STATE_HOME={} HC_SOCKET={} exec sh -c \"$1\"\n",
            far2_root.path().display(),
            tempest_hc::scratch_socket(far2_root.path(), &far2_name).display(),
        ),
    )
    .unwrap();
    scratch.client.remove_machine(far_machine).unwrap();
    scratch
        .client
        .add_machine_via(&format!("sh {}", link2.display()), far_machine, Some(&far2_name))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if scratch
            .client
            .machines()
            .is_ok_and(|ms| ms.iter().any(|m| m.name == far_machine && m.is_connected()))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let decoy_term = scratch
        .client
        .run(tempest_hc::RunParams {
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "stty -echo; read line; echo \"DECOY:$line\"; sleep 30".into(),
            ],
            cwd: Some("/tmp".into()),
            labels: std::collections::BTreeMap::from([
                (tempest_hc::labels::OWNER.to_owned(), "1".to_owned()),
                (tempest_hc::labels::TERMINAL.to_owned(), dup_id.to_owned()),
                (tempest_hc::labels::WORKTREE.to_owned(), remote_worktree.clone()),
                (tempest_hc::labels::KIND.to_owned(), "claude".to_owned()),
            ]),
            cols: 80,
            rows: 24,
            on: Some(far_machine.into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        decoy_term.address, remote_term.address,
        "regression requires replacement host to reuse the same short address"
    );
    let err = ctrl
        .send(SendMessageParams {
            target_id: dup_id.to_owned(),
            message: "must-not-hit-decoy".to_owned(),
            no_header: true,
            expected_address: Some(remote_term.address.clone()),
            expected_worktree: Some(remote_worktree.clone()),
            expected_kind: Some("claude".to_owned()),
            expected_machine_target: Some(far1_machine.target.clone()),
            expected_machine_id: Some(far1_machine.id.clone()),
            expected_instance: Some(remote_instance.to_owned()),
            expected_created_ms: Some(remote_term.created_ms),
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(err.code, "target_changed", "unexpected error on rebound host: {err:?}");
    std::thread::sleep(Duration::from_millis(100));
    let decoy_out = scratch.client.read(&decoy_term.address, 20).unwrap_or_default();
    assert!(
        !decoy_out.contains("must-not-hit-decoy"),
        "replacement host decoy must never receive remote-targeted batch: {decoy_out:?}"
    );
    let local_out = scratch.client.read(&local_term.address, 20).unwrap_or_default();
    assert!(
        !local_out.contains("must-not-hit-decoy"),
        "colliding local terminal must never receive failed remote batch: {local_out:?}"
    );

    // 4. Verify the replacement core (`far2`) decoy recipient's own inbox
    //    (same alias/tN, worktree, and agent ID!) inherits ZERO saved batches
    //    from `far1`. Kill the colliding local terminal first so `ctrl.messages`
    //    resolves `far2`'s decoy directly.
    scratch.client.kill(&local_term.address).unwrap();
    let decoy_inbox = ctrl.messages(Some(dup_id), None, false).unwrap();
    assert!(
        decoy_inbox.messages.is_empty(),
        "replacement core reusing alias/tN/worktree/id must never inherit far1's inbox: {:?}",
        decoy_inbox.messages
    );

    let _ = scratch.client.kill(&decoy_term.address);
    let _ = scratch.client.remove_machine(far_machine);
    let _ = far_client.stop_server();
    let _ = far2_client.stop_server();
}

#[test]
fn remote_exact_send_preserves_draft_wait_refuses_unsafe_multiline_and_errors_on_disconnect() {
    struct NullSink;
    impl tempest_hc::AttachSink for NullSink {
        fn data(&mut self, _: &[u8]) {}
        fn closed(&mut self, _: serde_json::Value) {}
    }

    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let hc_bin = tempest_core::config::PathResolver::default().resolve("hc", None).unwrap();
    let far_root = tempfile::Builder::new().prefix("tcd").tempdir_in("/tmp").unwrap();
    let far_home = far_root.path().join("home");
    std::fs::create_dir_all(&far_home).unwrap();
    let far_name = format!("far-draft-{}", std::process::id());
    // Stops the core however the test ends.
    let _far_core = ScratchCore::watch_far(&hc_bin, &far_name, far_root.path(), &scratch._core);
    let started_far = std::process::Command::new(&hc_bin)
        .args(["server", "start"])
        .env("HOME", &far_home)
        .env("HC_SESSION", &far_name)
        .env("XDG_STATE_HOME", far_root.path())
        .env_remove("XDG_RUNTIME_DIR")
        .env("HC_SOCKET", tempest_hc::scratch_socket(far_root.path(), &far_name))
        .output()
        .unwrap();
    assert!(started_far.status.success());
    let far_socket =
        far_root.path().join("herdr-core").join(&far_name).join(format!("{far_name}.sock"));
    let deadline = Instant::now() + Duration::from_secs(10);
    let far_client = loop {
        match HcClient::connect_socket(&far_socket) {
            Ok(client) => break client,
            Err(error) => assert!(Instant::now() < deadline, "{error}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let link = far_root.path().join("link.sh");
    std::fs::write(
        &link,
        format!(
            "unset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\nHOME={} XDG_STATE_HOME={} HC_SOCKET={} exec sh -c \"$1\"\n",
            far_home.display(),
            far_root.path().display(),
            tempest_hc::scratch_socket(far_root.path(), &far_name).display(),
        ),
    )
    .unwrap();
    let machine = "draftbox";
    scratch
        .client
        .add_machine_via(&format!("sh {}", link.display()), machine, Some(&far_name))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let far_machine = loop {
        if let Ok(ms) = scratch.client.machines()
            && let Some(m) = ms.into_iter().find(|m| m.name == machine && m.is_connected())
        {
            break m;
        }
        assert!(Instant::now() < deadline, "draftbox never connected");
        std::thread::sleep(Duration::from_millis(50));
    };

    let paths = Paths::new(scratch.dir.path());
    let remote_worktree = format!("ssh://{machine}/tmp");
    let mut ctrl = Control::new(scratch.client.clone(), paths.clone(), Caller::default());

    // 1a. Absent bracketed-paste mode on paste-without-Enter (`enter: Some(false)`):
    //     MUST still be refused with `multiline_unsafe` and deliver ZERO bytes.
    let no_bp_id = "remote-no-bp";
    let no_bp_inst = "inst-no-bp";
    let no_bp_term = scratch
        .client
        .run(tempest_hc::RunParams {
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "stty -echo; echo NOBP_READY; while IFS= read -r l; do echo \"NOBP:$l\"; done"
                    .into(),
            ],
            cwd: Some("/tmp".into()),
            labels: std::collections::BTreeMap::from([
                (tempest_hc::labels::OWNER.to_owned(), "1".to_owned()),
                (tempest_hc::labels::TERMINAL.to_owned(), no_bp_id.to_owned()),
                (tempest_hc::labels::WORKTREE.to_owned(), remote_worktree.clone()),
                (tempest_hc::labels::KIND.to_owned(), "claude".to_owned()),
                (tempest_hc::labels::INSTANCE.to_owned(), no_bp_inst.to_owned()),
            ]),
            cols: 80,
            rows: 24,
            on: Some(machine.into()),
            ..Default::default()
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !scratch.client.read(&no_bp_term.address, 20).unwrap_or_default().contains("NOBP_READY") {
        assert!(Instant::now() < deadline, "no-bp terminal never started");
        std::thread::sleep(Duration::from_millis(25));
    }
    let err = ctrl
        .send(SendMessageParams {
            target_id: no_bp_id.to_owned(),
            message: "first line\nsecond line".to_owned(),
            no_header: true,
            enter: Some(false),
            expected_address: Some(no_bp_term.address.clone()),
            expected_worktree: Some(remote_worktree.clone()),
            expected_kind: Some("claude".to_owned()),
            expected_machine_target: Some(far_machine.target.clone()),
            expected_machine_id: Some(far_machine.id.clone()),
            expected_instance: Some(no_bp_inst.to_owned()),
            expected_created_ms: Some(no_bp_term.created_ms),
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(err.code, "multiline_unsafe", "unexpected error: {err:?}");
    let no_bp_out = scratch.client.read(&no_bp_term.address, 20).unwrap_or_default();
    assert!(
        !no_bp_out.contains("NOBP:"),
        "refused multiline paste must write zero bytes: {no_bp_out:?}"
    );

    // 1b. Blocked agent (`tempest.status=blocked`): multiline auto-submit MUST
    //     refuse with `agent_needs_input`, write ZERO bytes to the PTY, and
    //     leave ZERO files in `$HOME/.local/share/tempest/messages/`.
    scratch
        .client
        .label(
            &no_bp_term.address,
            &std::collections::BTreeMap::from([
                (tempest_hc::labels::STATUS.to_owned(), "blocked:permission".to_owned()),
                (tempest_hc::labels::STATUS_AT.to_owned(), "9999999999999".to_owned()),
            ]),
        )
        .unwrap();
    let blocked_err = ctrl
        .send(SendMessageParams {
            target_id: no_bp_id.to_owned(),
            message: "blocked line 1\nblocked line 2".to_owned(),
            no_header: true,
            expected_address: Some(no_bp_term.address.clone()),
            expected_worktree: Some(remote_worktree.clone()),
            expected_kind: Some("claude".to_owned()),
            expected_machine_target: Some(far_machine.target.clone()),
            expected_machine_id: Some(far_machine.id.clone()),
            expected_instance: Some(no_bp_inst.to_owned()),
            expected_created_ms: Some(no_bp_term.created_ms),
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(blocked_err.code, "agent_needs_input", "unexpected error: {blocked_err:?}");
    let msgs_dir = far_home.join(".local/share/tempest/messages");
    assert!(
        !msgs_dir.exists() || std::fs::read_dir(&msgs_dir).unwrap().count() == 0,
        "blocked send must leave zero staged message files"
    );
    let no_bp_out = scratch.client.read(&no_bp_term.address, 20).unwrap_or_default();
    assert!(!no_bp_out.contains("NOBP:"), "blocked send must type zero bytes: {no_bp_out:?}");

    // Clear blocked status -> multiline auto-submit now succeeds safely via
    // private 0600 file + single-line pointer (even without bracketed paste!),
    // while pruning expired message files and preserving foreign files.
    scratch
        .client
        .label(
            &no_bp_term.address,
            &std::collections::BTreeMap::from([
                (tempest_hc::labels::STATUS.to_owned(), "idle".to_owned()),
                (tempest_hc::labels::STATUS_AT.to_owned(), "9999999999999".to_owned()),
            ]),
        )
        .unwrap();
    std::fs::create_dir_all(&msgs_dir).unwrap();
    let expired_msg = msgs_dir.join("1000-0123456789abcdef0123456789abcdef.md");
    let foreign_file = msgs_dir.join("user-note.md");
    std::fs::write(&expired_msg, "old batch\n").unwrap();
    std::fs::write(&foreign_file, "keep me\n").unwrap();

    let large_body = format!(
        "Please address these review comments:\n- line 1\n- line 2\n{}",
        "comment detail line\n".repeat(400)
    );
    ctrl.send(SendMessageParams {
        target_id: no_bp_id.to_owned(),
        message: large_body.clone(),
        no_header: true,
        expected_address: Some(no_bp_term.address.clone()),
        expected_worktree: Some(remote_worktree.clone()),
        expected_kind: Some("claude".to_owned()),
        expected_machine_target: Some(far_machine.target.clone()),
        expected_machine_id: Some(far_machine.id.clone()),
        expected_instance: Some(no_bp_inst.to_owned()),
        expected_created_ms: Some(no_bp_term.created_ms),
        ..Default::default()
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let delivered_out = loop {
        let out = scratch.client.read(&no_bp_term.address, 40).unwrap_or_default();
        if out.contains("NOBP:Please read and follow the instructions in ") {
            break out;
        }
        assert!(Instant::now() < deadline, "never saw single-line pointer: {out:?}");
        std::thread::sleep(Duration::from_millis(25));
    };
    let nobp_lines: Vec<&str> = delivered_out.lines().filter(|l| l.starts_with("NOBP:")).collect();
    assert_eq!(nobp_lines.len(), 1, "expected exactly one line typed: {nobp_lines:?}");
    assert!(!expired_msg.exists(), "expired Tempest message file must be pruned");
    assert!(foreign_file.exists(), "foreign file in messages/ must never be pruned");
    let staged_files: Vec<std::path::PathBuf> = std::fs::read_dir(&msgs_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p != &foreign_file)
        .collect();
    assert_eq!(staged_files.len(), 1, "expected 1 staged message file: {staged_files:?}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&staged_files[0]).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "staged remote batch file must have mode 0600");
        let dir_mode = std::fs::metadata(&msgs_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "messages directory must have mode 0700");
    }
    assert_eq!(std::fs::read_to_string(&staged_files[0]).unwrap(), large_body);

    // 1c. Symlinked messages dir MUST fail closed (`multiline_unsafe`) with
    //     zero bytes written to symlink target or PTY.
    #[cfg(unix)]
    {
        let victim_dir = far_root.path().join("victim");
        std::fs::create_dir_all(&victim_dir).unwrap();
        std::fs::remove_dir_all(&msgs_dir).unwrap();
        std::os::unix::fs::symlink(&victim_dir, &msgs_dir).unwrap();
        let sym_err = ctrl
            .send(SendMessageParams {
                target_id: no_bp_id.to_owned(),
                message: "sym1\nsym2".to_owned(),
                no_header: true,
                expected_address: Some(no_bp_term.address.clone()),
                expected_worktree: Some(remote_worktree.clone()),
                expected_kind: Some("claude".to_owned()),
                expected_machine_target: Some(far_machine.target.clone()),
                expected_machine_id: Some(far_machine.id.clone()),
                expected_instance: Some(no_bp_inst.to_owned()),
                expected_created_ms: Some(no_bp_term.created_ms),
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(sym_err.code, "multiline_unsafe", "unexpected error: {sym_err:?}");
        assert_eq!(std::fs::read_dir(&victim_dir).unwrap().count(), 0);
        std::fs::remove_file(&msgs_dir).unwrap();

        // 1d. Group/world-writable `$HOME`, `.local`, or `.local/share` MUST
        //     fail closed (`multiline_unsafe`) with zero files written!
        std::fs::create_dir_all(&msgs_dir).unwrap();
        let share_dir = far_home.join(".local/share");
        let local_dir = far_home.join(".local");
        for (label, target_dir, bad_mode, restore_mode) in [
            ("share", &share_dir, 0o777, 0o700),
            (".local", &local_dir, 0o775, 0o700),
            ("HOME", &far_home, 0o775, 0o700),
        ] {
            std::fs::set_permissions(target_dir, std::fs::Permissions::from_mode(bad_mode))
                .unwrap();
            let perm_err = ctrl
                .send(SendMessageParams {
                    target_id: no_bp_id.to_owned(),
                    message: "writable1\nwritable2".to_owned(),
                    no_header: true,
                    expected_address: Some(no_bp_term.address.clone()),
                    expected_worktree: Some(remote_worktree.clone()),
                    expected_kind: Some("claude".to_owned()),
                    expected_machine_target: Some(far_machine.target.clone()),
                    expected_machine_id: Some(far_machine.id.clone()),
                    expected_instance: Some(no_bp_inst.to_owned()),
                    expected_created_ms: Some(no_bp_term.created_ms),
                    ..Default::default()
                })
                .unwrap_err();
            std::fs::set_permissions(target_dir, std::fs::Permissions::from_mode(restore_mode))
                .unwrap();
            assert_eq!(
                perm_err.code, "multiline_unsafe",
                "writable {label} must fail closed: {perm_err:?}"
            );
            assert_eq!(
                std::fs::read_dir(&msgs_dir).unwrap().count(),
                0,
                "writable {label} must write zero staged files"
            );
        }

        // 1e. Near-limit escape-heavy multiline payload (~1.5 MiB of quotes,
        //     backslashes, and newlines) would exceed a 5 MiB hex-of-JSON cap,
        //     and must succeed cleanly via base64 wire framing!
        let escape_unit = "\"\\\n";
        let escape_heavy = escape_unit.repeat(500_000); // 1.5 MiB raw
        ctrl.send(SendMessageParams {
            target_id: no_bp_id.to_owned(),
            message: escape_heavy.clone(),
            no_header: true,
            expected_address: Some(no_bp_term.address.clone()),
            expected_worktree: Some(remote_worktree.clone()),
            expected_kind: Some("claude".to_owned()),
            expected_machine_target: Some(far_machine.target.clone()),
            expected_machine_id: Some(far_machine.id.clone()),
            expected_instance: Some(no_bp_inst.to_owned()),
            expected_created_ms: Some(no_bp_term.created_ms),
            ..Default::default()
        })
        .expect("1.5 MiB escape-heavy multiline payload must succeed under base64 framing");
        let staged_heavy: Vec<_> = std::fs::read_dir(&msgs_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .collect();
        assert_eq!(staged_heavy.len(), 1);
        assert_eq!(std::fs::read_to_string(&staged_heavy[0]).unwrap(), escape_heavy);
    }
    let _ = scratch.client.kill(&no_bp_term.address);

    // 2. Preexisting user draft on a remote agent: `terminal.send` waits until
    //    the viewer clears/submits their draft, then submits a multiline batch
    //    safely via private file + single-line pointer without tramping the draft.
    let bp_id = "remote-bp-agent";
    let bp_inst = "inst-bp-agent";
    let bp_prog = r#"import sys, tty
fd = sys.stdin.fileno()
tty.setcbreak(fd)
sys.stdout.write('\x1b[?2004hBP_READY\n')
sys.stdout.flush()
buf = b''
while True:
    ch = sys.stdin.buffer.read(1)
    if not ch:
        break
    buf += ch
    if ch in (b'\r', b'\n'):
        print('RECV:' + repr(buf), flush=True)
        buf = b''
"#;
    let bp_term = scratch
        .client
        .run(tempest_hc::RunParams {
            argv: vec!["python3".into(), "-c".into(), bp_prog.into()],
            cwd: Some("/tmp".into()),
            labels: std::collections::BTreeMap::from([
                (tempest_hc::labels::OWNER.to_owned(), "1".to_owned()),
                (tempest_hc::labels::TERMINAL.to_owned(), bp_id.to_owned()),
                (tempest_hc::labels::WORKTREE.to_owned(), remote_worktree.clone()),
                (tempest_hc::labels::KIND.to_owned(), "claude".to_owned()),
                (tempest_hc::labels::INSTANCE.to_owned(), bp_inst.to_owned()),
            ]),
            cols: 80,
            rows: 24,
            on: Some(machine.into()),
            ..Default::default()
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !scratch.client.read(&bp_term.address, 20).unwrap_or_default().contains("BP_READY") {
        assert!(Instant::now() < deadline, "bp terminal never printed BP_READY");
        std::thread::sleep(Duration::from_millis(25));
    }

    // Attach a viewer and type a partial user draft WITHOUT pressing Enter.
    let viewer = scratch.client.attach(&bp_term.address, 80, 24, 0, Box::new(NullSink)).unwrap();
    viewer.write(b"my-partial-draft");
    std::thread::sleep(Duration::from_millis(100));

    let bg_client = scratch.client.clone();
    let bg_paths = paths.clone();
    let send_params = SendMessageParams {
        target_id: bp_id.to_owned(),
        message: "review line 1\nreview line 2".to_owned(),
        no_header: true,
        expected_address: Some(bp_term.address.clone()),
        expected_worktree: Some(remote_worktree.clone()),
        expected_kind: Some("claude".to_owned()),
        expected_machine_target: Some(far_machine.target.clone()),
        expected_machine_id: Some(far_machine.id.clone()),
        expected_instance: Some(bp_inst.to_owned()),
        expected_created_ms: Some(bp_term.created_ms),
        ..Default::default()
    };
    let send_params_clone = send_params.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut c = Control::new(bg_client, bg_paths, Caller::default());
        let _ = done_tx.send(c.send(send_params_clone));
    });

    // While the user's draft is still active, `send` MUST hold (not immediately
    // slam into `"my-partial-draft"`!).
    assert!(
        done_rx.recv_timeout(Duration::from_millis(450)).is_err(),
        "remote send must wait while user has an active draft instead of submitting immediately"
    );

    // User finishes their own draft with Enter -> queued review now submits cleanly.
    viewer.write(b"\r");
    let send_res = done_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("send must complete once user submits their draft");
    assert!(send_res.is_ok(), "safe remote send failed: {send_res:?}");

    let deadline = Instant::now() + Duration::from_secs(5);
    let bp_out = loop {
        let out = scratch.client.read(&bp_term.address, 40).unwrap_or_default();
        if out.contains("Please read and follow the instructions in ") {
            break out;
        }
        assert!(Instant::now() < deadline, "never saw review pointer delivered: {out:?}");
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(
        bp_out.contains("my-partial-draft")
            && bp_out.contains("Please read and follow the instructions in ")
            && !bp_out.contains("review line 1"),
        "expected draft and single-line pointer delivered separately without raw multiline typing: {bp_out:?}"
    );

    // 3. Disconnect before submit: type a blocking draft so `terminal.send`
    //    waits on the remote core, then stop the remote core BEFORE submit
    //    completes. `Control::send` MUST return `Err` (never `Ok`).
    viewer.write(b"blocking-draft");
    std::thread::sleep(Duration::from_millis(100));
    let bg_client2 = scratch.client.clone();
    let bg_paths2 = paths;
    let (done_tx2, done_rx2) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut c = Control::new(bg_client2, bg_paths2, Caller::default());
        let _ = done_tx2.send(c.send(send_params));
    });
    assert!(
        done_rx2.recv_timeout(Duration::from_millis(350)).is_err(),
        "second send should be holding on blocking-draft"
    );
    let _ = far_client.stop_server();
    let _ = scratch.client.remove_machine(machine);
    let disconnected_res = done_rx2
        .recv_timeout(Duration::from_secs(15))
        .expect("disconnected send must return promptly");
    assert!(
        disconnected_res.is_err(),
        "disconnect before submit must return Err so comments stay Pending, got: {disconnected_res:?}"
    );
    viewer.detach();
}

#[test]
fn remote_send_zero_disclosure_on_rebind_continuous_output_mode_drop_and_wait_unresolved_caller() {
    struct NullSink;
    impl tempest_hc::AttachSink for NullSink {
        fn data(&mut self, _: &[u8]) {}
        fn closed(&mut self, _: serde_json::Value) {}
    }

    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let hc_bin = tempest_core::config::PathResolver::default().resolve("hc", None).unwrap();
    let start_far = |prefix: &str, suffix: &str| {
        let root = tempfile::Builder::new().prefix(prefix).tempdir_in("/tmp").unwrap();
        let home = root.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let name = format!("{suffix}-{}", std::process::id());
        // Stops the core however the test ends.
        let core = ScratchCore::watch_far(&hc_bin, &name, root.path(), &scratch._core);
        let started = std::process::Command::new(&hc_bin)
            .args(["server", "start"])
            .env("HOME", &home)
            .env("HC_SESSION", &name)
            .env("XDG_STATE_HOME", root.path())
            .env_remove("XDG_RUNTIME_DIR")
            .env("HC_SOCKET", tempest_hc::scratch_socket(root.path(), &name))
            .output()
            .unwrap();
        assert!(started.status.success());
        let sock = root.path().join("herdr-core").join(&name).join(format!("{name}.sock"));
        let deadline = Instant::now() + Duration::from_secs(10);
        let client = loop {
            match HcClient::connect_socket(&sock) {
                Ok(c) => break c,
                Err(e) => assert!(Instant::now() < deadline, "{e}"),
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        (root, home, name, client, core)
    };

    let (far1_root, far1_home, far1_name, far1_client, _far1_core) = start_far("rz1", "f1z");
    let (far2_root, far2_home, far2_name, far2_client, _far2_core) = start_far("rz2", "f2z");
    let wire_log = far2_root.path().join("far2_wire.log");

    let link1 = far1_root.path().join("link.sh");
    std::fs::write(
        &link1,
        format!(
            "unset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\nHOME={} XDG_STATE_HOME={} HC_SOCKET={} exec sh -c \"$1\"\n",
            far1_home.display(),
            far1_root.path().display(),
            tempest_hc::scratch_socket(far1_root.path(), &far1_name).display(),
        ),
    )
    .unwrap();
    // Wrap `far2`'s transport link with `tee` capturing EVERY byte that crosses
    // the wire from the Mac into `far2` (argv, stdin, RPCs, PTY frames).
    let link2 = far2_root.path().join("link.sh");
    std::fs::write(
        &link2,
        format!(
            "unset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\ntee -a {} | HOME={} XDG_STATE_HOME={} HC_SOCKET={} sh -c \"$1\"\n",
            wire_log.display(),
            far2_home.display(),
            far2_root.path().display(),
            tempest_hc::scratch_socket(far2_root.path(), &far2_name).display(),
        ),
    )
    .unwrap();

    let machine = "zerobox";
    scratch
        .client
        .add_machine_via(&format!("sh {}", link1.display()), machine, Some(&far1_name))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let far1_machine = loop {
        if let Ok(ms) = scratch.client.machines()
            && let Some(m) = ms.into_iter().find(|m| m.name == machine && m.is_connected())
        {
            break m;
        }
        assert!(Instant::now() < deadline, "zerobox never connected");
        std::thread::sleep(Duration::from_millis(50));
    };

    let paths = Paths::new(scratch.dir.path());
    let remote_worktree = format!("ssh://{machine}/tmp");

    // 1. Continuous progress output faster than 100ms (every 20ms) MUST NOT
    //    starve the bracketed-paste probe (`ModeSniffer` strict 450ms absolute
    //    deadline on `enter: Some(false)`).
    let noisy_id = "noisy-bp-agent";
    let noisy_inst = "inst-noisy-1";
    let noisy_prog = r#"import sys, threading, time, tty
tty.setcbreak(0)
sys.stdout.write('\x1b[?2004hNOISY_READY\n')
sys.stdout.flush()
def spam():
    while True:
        sys.stdout.write('.')
        sys.stdout.flush()
        time.sleep(0.02)
threading.Thread(target=spam, daemon=True).start()
buf = b''
while True:
    ch = sys.stdin.buffer.read(1)
    if not ch:
        break
    buf += ch
    if b'noisy_raw_2' in buf or ch in (b'\r', b'\n'):
        sys.stdout.write('\nGOT_NOISY:' + repr(buf) + '\n')
        sys.stdout.flush()
        buf = b''
"#;
    let noisy_term = scratch
        .client
        .run(tempest_hc::RunParams {
            argv: vec!["python3".into(), "-c".into(), noisy_prog.into()],
            cwd: Some("/tmp".into()),
            labels: std::collections::BTreeMap::from([
                (tempest_hc::labels::OWNER.to_owned(), "1".to_owned()),
                (tempest_hc::labels::TERMINAL.to_owned(), noisy_id.to_owned()),
                (tempest_hc::labels::WORKTREE.to_owned(), remote_worktree.clone()),
                (tempest_hc::labels::KIND.to_owned(), "claude".to_owned()),
                (tempest_hc::labels::INSTANCE.to_owned(), noisy_inst.to_owned()),
            ]),
            cols: 80,
            rows: 24,
            on: Some(machine.into()),
            ..Default::default()
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !scratch.client.read(&noisy_term.address, 20).unwrap_or_default().contains("NOISY_READY")
    {
        assert!(Instant::now() < deadline, "noisy terminal never started");
        std::thread::sleep(Duration::from_millis(25));
    }
    let mut ctrl = Control::new(scratch.client.clone(), paths.clone(), Caller::default());
    let started_raw = Instant::now();
    ctrl.send(SendMessageParams {
        target_id: noisy_id.to_owned(),
        message: "noisy_raw_1\nnoisy_raw_2".to_owned(),
        no_header: true,
        enter: Some(false),
        expected_address: Some(noisy_term.address.clone()),
        expected_worktree: Some(remote_worktree.clone()),
        expected_kind: Some("claude".to_owned()),
        expected_machine_target: Some(far1_machine.target.clone()),
        expected_machine_id: Some(far1_machine.id.clone()),
        expected_instance: Some(noisy_inst.to_owned()),
        expected_created_ms: Some(noisy_term.created_ms),
        ..Default::default()
    })
    .unwrap();
    assert!(
        started_raw.elapsed() < Duration::from_secs(5),
        "infinite 20ms progress output starved raw multiline probe: {:?}",
        started_raw.elapsed()
    );
    let _ = scratch.client.kill(&noisy_term.address);

    // 2. Concurrent draft release + bracketed-paste mode-off (`\x1b[?2004l`) on
    //    multiline auto-submit: file-based delivery writes the multiline batch
    //    to a private 0600 file and sends ONLY a single-line pointer through
    //    `terminal.send`, so the user's draft submits untouched and raw
    //    newlines are NEVER split into the PTY even when ?2004l drops mid-draft!
    let drop_flag = far1_root.path().join("drop_bp.flag");
    let drop_id = "drop-bp-agent";
    let drop_inst = "inst-drop-1";
    let drop_prog = format!(
        r#"import os, sys, threading, time, tty
tty.setcbreak(0)
sys.stdout.write('\x1b[?2004hDROP_READY\n')
sys.stdout.flush()
def watch():
    while not os.path.exists({flag:?}):
        time.sleep(0.005)
    sys.stdout.write('\x1b[?2004lBP_DISABLED\n')
    sys.stdout.flush()
threading.Thread(target=watch, daemon=True).start()
buf = b''
while True:
    ch = sys.stdin.buffer.read(1)
    if not ch:
        break
    buf += ch
    if ch in (b'\r', b'\n'):
        sys.stdout.write('\nGOT_DROP:' + repr(buf) + '\n')
        sys.stdout.flush()
        buf = b''
"#,
        flag = drop_flag.to_string_lossy()
    );
    let drop_term = scratch
        .client
        .run(tempest_hc::RunParams {
            argv: vec!["python3".into(), "-c".into(), drop_prog],
            cwd: Some("/tmp".into()),
            labels: std::collections::BTreeMap::from([
                (tempest_hc::labels::OWNER.to_owned(), "1".to_owned()),
                (tempest_hc::labels::TERMINAL.to_owned(), drop_id.to_owned()),
                (tempest_hc::labels::WORKTREE.to_owned(), remote_worktree.clone()),
                (tempest_hc::labels::KIND.to_owned(), "claude".to_owned()),
                (tempest_hc::labels::INSTANCE.to_owned(), drop_inst.to_owned()),
            ]),
            cols: 80,
            rows: 24,
            on: Some(machine.into()),
            ..Default::default()
        })
        .unwrap();
    let drop_short = drop_term.address.split_once('/').unwrap().1.to_owned();
    // Allocate a live terminal on `far2` at the EXACT same short address as
    // `drop_term` BEFORE step 3 advances `far2`'s terminal counter, so step
    // 3d/3e can prove any alias-based `hc.label` never taints it!
    let mut far2_same_short = None;
    for _ in 0..8 {
        let t = far2_client
            .run(tempest_hc::RunParams {
                argv: vec!["cat".into()],
                cwd: Some("/tmp".into()),
                labels: std::collections::BTreeMap::new(),
                cols: 80,
                rows: 24,
                on: None,
                ..Default::default()
            })
            .unwrap();
        if t.address == drop_short {
            far2_same_short = Some(t.address);
            break;
        }
        let _ = far2_client.kill(&t.address);
    }
    let far2_same_short =
        far2_same_short.expect("should allocate matching short address on far2 for label check");

    let deadline = Instant::now() + Duration::from_secs(5);
    while !scratch.client.read(&drop_term.address, 20).unwrap_or_default().contains("DROP_READY") {
        assert!(Instant::now() < deadline, "drop terminal never started");
        std::thread::sleep(Duration::from_millis(25));
    }
    let viewer = scratch.client.attach(&drop_term.address, 80, 24, 0, Box::new(NullSink)).unwrap();
    viewer.write(b"draft-before-drop");
    std::thread::sleep(Duration::from_millis(100));

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
    let bg_hc = scratch.client.clone();
    let bg_paths = paths.clone();
    let drop_params = SendMessageParams {
        target_id: drop_id.to_owned(),
        message: "SAFE_MULTILINE_1\nSAFE_MULTILINE_2".to_owned(),
        no_header: true,
        expected_address: Some(drop_term.address.clone()),
        expected_worktree: Some(remote_worktree.clone()),
        expected_kind: Some("claude".to_owned()),
        expected_machine_target: Some(far1_machine.target.clone()),
        expected_machine_id: Some(far1_machine.id.clone()),
        expected_instance: Some(drop_inst.to_owned()),
        expected_created_ms: Some(drop_term.created_ms),
        ..Default::default()
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let b1 = barrier.clone();
    std::thread::spawn(move || {
        let mut c = Control::new(bg_hc, bg_paths, Caller::default());
        b1.wait();
        let _ = tx.send(c.send(drop_params));
    });
    let b2 = barrier.clone();
    let drop_flag_bg = drop_flag.clone();
    std::thread::spawn(move || {
        b2.wait();
        std::fs::write(&drop_flag_bg, "1").unwrap();
    });
    // Trigger send, mode-off, and draft release simultaneously!
    barrier.wait();
    viewer.write(b"\r");

    let drop_res = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("multiline remote auto-submit must complete cleanly");
    assert!(drop_res.is_ok(), "unexpected error: {drop_res:?}");
    let deadline = Instant::now() + Duration::from_secs(5);
    let drop_out = loop {
        let out = scratch.client.read(&drop_term.address, 40).unwrap_or_default();
        if out.contains("draft-before-drop")
            && out.contains("BP_DISABLED")
            && out.contains("Please read and follow the instructions in ")
        {
            break out;
        }
        assert!(Instant::now() < deadline, "never saw draft, BP_DISABLED & pointer: {out:?}");
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(
        !drop_out.contains("SAFE_MULTILINE_1") && !drop_out.contains("SAFE_MULTILINE_2"),
        "raw multiline lines must never be typed directly into PTY: {drop_out:?}"
    );
    let far1_msgs = far1_home.join(".local/share/tempest/messages");
    let far1_files: Vec<_> =
        std::fs::read_dir(&far1_msgs).unwrap().filter_map(Result::ok).map(|e| e.path()).collect();
    assert_eq!(far1_files.len(), 1);
    assert_eq!(
        std::fs::read_to_string(&far1_files[0]).unwrap(),
        "SAFE_MULTILINE_1\nSAFE_MULTILINE_2"
    );
    viewer.detach();

    // 3. Rebind immediately before remote dispatch with a MULTILINE secret:
    //    assert ZERO payload bytes (plaintext OR hex-encoded) ever cross the
    //    wire to `far2`, and ZERO files are written in `far2`'s messages dir!
    let secret_marker = "TOP_SECRET_REVIEW_LINE_1\nTOP_SECRET_REVIEW_PAYLOAD_987654321";
    let secret_hex: String = secret_marker.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
    let secret_b64 = tempest_core::companion::store::base64_encode(secret_marker.as_bytes());
    let hook_client = scratch.client.clone();
    let link2_cmd = format!("sh {}", link2.display());
    let far2_name_hook = far2_name.clone();
    ctrl.set_before_remote_send_hook(Some(std::sync::Arc::new(move || {
        hook_client.remove_machine(machine).unwrap();
        hook_client.add_machine_via(&link2_cmd, machine, Some(&far2_name_hook)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !hook_client.machines().unwrap().iter().any(|m| m.name == machine && m.is_connected())
        {
            assert!(Instant::now() < deadline, "far2 never connected in rebind hook");
            std::thread::sleep(Duration::from_millis(25));
        }
    })));
    let rebind_err = ctrl
        .send(SendMessageParams {
            target_id: drop_id.to_owned(),
            message: secret_marker.to_owned(),
            no_header: true,
            expected_address: Some(drop_term.address.clone()),
            expected_worktree: Some(remote_worktree.clone()),
            expected_kind: Some("claude".to_owned()),
            expected_machine_target: Some(far1_machine.target.clone()),
            expected_machine_id: Some(far1_machine.id.clone()),
            expected_instance: Some(drop_inst.to_owned()),
            expected_created_ms: Some(drop_term.created_ms),
            ..Default::default()
        })
        .unwrap_err();
    ctrl.set_before_remote_send_hook(None);
    assert_eq!(rebind_err.code, "target_changed", "unexpected rebind error: {rebind_err:?}");
    std::thread::sleep(Duration::from_millis(150));
    let wire_bytes =
        std::fs::read(&wire_log).expect("far2 wire capture log must exist and be readable");
    let wire_text = String::from_utf8_lossy(&wire_bytes);
    assert!(
        !wire_bytes.is_empty() && wire_text.contains("tempest.send-helper"),
        "positive control failed: far2 wire log did not capture helper launch traffic: {wire_text:?}"
    );
    assert!(
        !wire_text.contains(secret_marker)
            && !wire_text.contains("TOP_SECRET_REVIEW_LINE_1")
            && !wire_text.contains("TOP_SECRET_REVIEW_PAYLOAD_987654321")
            && !wire_text.contains(&secret_hex)
            && !wire_text.contains(&secret_b64),
        "rebound host wire stream must contain ZERO review payload bytes!"
    );
    assert!(
        !far2_home.join(".local/share/tempest/messages").exists(),
        "rebound host must never receive any staged message file"
    );

    // 3b. Default ID-only CLI/MCP send (`expected_*` all `None`) to a running
    //     remote agent MUST also route through the verified private-file helper:
    //     multiline delivery uses a single-line pointer + 0600 file, AND a
    //     rebind before send is refused with `target_changed` + zero bytes to far2!
    scratch.client.remove_machine(machine).unwrap();
    scratch
        .client
        .add_machine_via(&format!("sh {}", link1.display()), machine, Some(&far1_name))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !scratch.client.machines().unwrap().iter().any(|m| m.name == machine && m.is_connected())
    {
        assert!(Instant::now() < deadline, "far1 never reconnected before step 3b");
        std::thread::sleep(Duration::from_millis(25));
    }
    let cli_body = "CLI_ID_ONLY_LINE_1\nCLI_ID_ONLY_LINE_2";
    ctrl.send(SendMessageParams {
        target_id: drop_id.to_owned(),
        message: cli_body.to_owned(),
        no_header: true,
        ..Default::default()
    })
    .expect("ID-only CLI/MCP multiline send to remote agent must succeed");
    let far1_cli_files: Vec<_> =
        std::fs::read_dir(&far1_msgs).unwrap().filter_map(Result::ok).map(|e| e.path()).collect();
    assert!(
        far1_cli_files.iter().any(|p| std::fs::read_to_string(p).ok().as_deref() == Some(cli_body)),
        "ID-only CLI/MCP multiline send must stage exact body in private host file"
    );
    let drop_out_after_cli = scratch.client.read(&drop_term.address, 60).unwrap_or_default();
    assert!(
        !drop_out_after_cli.contains("CLI_ID_ONLY_LINE_1"),
        "ID-only CLI/MCP multiline send must not type raw newlines into PTY: {drop_out_after_cli:?}"
    );

    let cli_secret = "CLI_ID_ONLY_SECRET_1\nCLI_ID_ONLY_SECRET_2";
    let cli_secret_b64 = tempest_core::companion::store::base64_encode(cli_secret.as_bytes());
    let hook_client_cli = scratch.client.clone();
    let link2_cmd_cli = format!("sh {}", link2.display());
    let far2_name_cli = far2_name.clone();
    ctrl.set_before_remote_send_hook(Some(std::sync::Arc::new(move || {
        hook_client_cli.remove_machine(machine).unwrap();
        hook_client_cli.add_machine_via(&link2_cmd_cli, machine, Some(&far2_name_cli)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !hook_client_cli
            .machines()
            .unwrap()
            .iter()
            .any(|m| m.name == machine && m.is_connected())
        {
            assert!(Instant::now() < deadline, "far2 never connected in CLI rebind hook");
            std::thread::sleep(Duration::from_millis(25));
        }
    })));
    let cli_rebind_err = ctrl
        .send(SendMessageParams {
            target_id: drop_id.to_owned(),
            message: cli_secret.to_owned(),
            no_header: true,
            ..Default::default()
        })
        .unwrap_err();
    ctrl.set_before_remote_send_hook(None);
    assert_eq!(
        cli_rebind_err.code, "target_changed",
        "unexpected CLI rebind err: {cli_rebind_err:?}"
    );
    let wire_after_cli = String::from_utf8_lossy(&std::fs::read(&wire_log).unwrap()).into_owned();
    assert!(
        !wire_after_cli.contains("CLI_ID_ONLY_SECRET_1")
            && !wire_after_cli.contains(&cli_secret_b64),
        "ID-only CLI/MCP rebind must transmit ZERO payload bytes to far2"
    );

    // 3c. Rebind BETWEEN ID lookup (`self.agent`) and machine-ID lookup
    //     (`machine_id_for_address`) on an ID-only send: even though `far2`
    //     passes the core handshake, Phase 1 `VERIFY` fails on `far2` BEFORE
    //     Phase 2 `BODY` is ever sent — asserting ZERO message body bytes on `far2`!
    scratch.client.remove_machine(machine).unwrap();
    scratch
        .client
        .add_machine_via(&format!("sh {}", link1.display()), machine, Some(&far1_name))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !scratch.client.machines().unwrap().iter().any(|m| m.name == machine && m.is_connected())
    {
        assert!(Instant::now() < deadline, "far1 never reconnected before step 3c");
        std::thread::sleep(Duration::from_millis(25));
    }
    let mid_lookup_secret = "MID_LOOKUP_SECRET_LINE_1\nMID_LOOKUP_SECRET_PAYLOAD_777";
    let mid_lookup_secret_b64 =
        tempest_core::companion::store::base64_encode(mid_lookup_secret.as_bytes());
    let hook_client_mid = scratch.client.clone();
    let link2_cmd_mid = format!("sh {}", link2.display());
    let far2_name_mid = far2_name.clone();
    ctrl.set_before_machine_id_lookup_hook(Some(std::sync::Arc::new(move || {
        hook_client_mid.remove_machine(machine).unwrap();
        hook_client_mid.add_machine_via(&link2_cmd_mid, machine, Some(&far2_name_mid)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !hook_client_mid
            .machines()
            .unwrap()
            .iter()
            .any(|m| m.name == machine && m.is_connected())
        {
            assert!(Instant::now() < deadline, "far2 never connected in mid-lookup hook");
            std::thread::sleep(Duration::from_millis(25));
        }
    })));
    let mid_lookup_err = ctrl
        .send(SendMessageParams {
            target_id: drop_id.to_owned(),
            message: mid_lookup_secret.to_owned(),
            no_header: true,
            ..Default::default()
        })
        .unwrap_err();
    ctrl.set_before_machine_id_lookup_hook(None);
    assert!(
        matches!(mid_lookup_err.code.as_str(), "target_changed" | "agent_not_running"),
        "expected refusal on mid-lookup rebind, got: {mid_lookup_err:?}"
    );
    let wire_after_mid = String::from_utf8_lossy(&std::fs::read(&wire_log).unwrap()).into_owned();
    assert!(
        !wire_after_mid.contains("MID_LOOKUP_SECRET_LINE_1")
            && !wire_after_mid.contains("MID_LOOKUP_SECRET_PAYLOAD_777")
            && !wire_after_mid.contains(&mid_lookup_secret_b64),
        "rebind between ID lookup and machine-ID lookup must transmit ZERO body bytes to far2!"
    );

    // 3d. Two real sender identities + canonical `labels::SENDER` (`tempest.sender`)
    //     + post-ACK rebind:
    //     - Sending from `sender_a` stamps `tempest.sender = sender_a`, updates
    //       `lastSenderAgentId`, and routes `reply()` to `sender_a`.
    //     - Sending from `sender_b` with a rebind right AFTER remote `ACK:OK;`
    //       stamps `tempest.sender = sender_b` on `far1` (never on `far2`'s
    //       same-address terminal!), records the inbox under `far1`'s verified
    //       `core_id`, and routes subsequent `reply()` to `sender_b`!
    scratch.client.remove_machine(machine).unwrap();
    scratch
        .client
        .add_machine_via(&format!("sh {}", link1.display()), machine, Some(&far1_name))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !scratch.client.machines().unwrap().iter().any(|m| m.name == machine && m.is_connected())
    {
        assert!(Instant::now() < deadline, "far1 never reconnected before step 3d");
        std::thread::sleep(Duration::from_millis(25));
    }
    let sender_a_id = "sender-agent-alpha";
    let sender_b_id = "sender-agent-beta";
    let spawn_local_sender = |id: &str| {
        scratch
            .client
            .run(tempest_hc::RunParams {
                argv: vec!["cat".into()],
                cwd: Some("/tmp".into()),
                labels: std::collections::BTreeMap::from([
                    (tempest_hc::labels::OWNER.to_owned(), "1".to_owned()),
                    (tempest_hc::labels::TERMINAL.to_owned(), id.to_owned()),
                    (tempest_hc::labels::WORKTREE.to_owned(), "/tmp".to_owned()),
                    (tempest_hc::labels::KIND.to_owned(), "claude".to_owned()),
                ]),
                cols: 80,
                rows: 24,
                on: None,
                ..Default::default()
            })
            .unwrap()
    };
    let sender_a_term = spawn_local_sender(sender_a_id);
    let sender_b_term = spawn_local_sender(sender_b_id);

    let mut ctrl_a = Control::new(
        scratch.client.clone(),
        paths.clone(),
        Caller { agent_id: Some(sender_a_id.to_owned()), ..Default::default() },
    );
    ctrl_a
        .send(SendMessageParams {
            target_id: drop_id.to_owned(),
            message: "HELLO_FROM_ALPHA_1\nHELLO_FROM_ALPHA_2".to_owned(),
            no_header: true,
            ..Default::default()
        })
        .expect("send from sender_a must succeed");
    let drop_info_a = ctrl_a
        .agents(None, true)
        .unwrap()
        .into_iter()
        .find(|a| a.id == drop_id)
        .expect("drop_id must be listed");
    assert_eq!(
        drop_info_a.last_sender_agent_id.as_deref(),
        Some(sender_a_id),
        "remote helper must stamp canonical labels::SENDER (tempest.sender) for sender_a"
    );
    let mut ctrl_remote_reply = Control::new(
        scratch.client.clone(),
        paths.clone(),
        Caller { agent_id: Some(drop_id.to_owned()), ..Default::default() },
    );
    let reply_a = ctrl_remote_reply
        .reply("REPLY_TO_ALPHA".to_owned(), None, true, true)
        .expect("reply after sender_a must succeed");
    assert_eq!(reply_a.target_id, sender_a_id, "reply must route to sender_a");

    let post_ack_msg = "POST_ACK_BOOKKEEPING_LINE_1\nPOST_ACK_BOOKKEEPING_LINE_2";
    let hook_client_ack = scratch.client.clone();
    let link2_cmd_ack = format!("sh {}", link2.display());
    let far2_name_ack = far2_name.clone();
    let mut ctrl_b = Control::new(
        scratch.client.clone(),
        paths.clone(),
        Caller { agent_id: Some(sender_b_id.to_owned()), ..Default::default() },
    );
    ctrl_b.set_after_remote_ack_hook(Some(std::sync::Arc::new(move || {
        hook_client_ack.remove_machine(machine).unwrap();
        hook_client_ack.add_machine_via(&link2_cmd_ack, machine, Some(&far2_name_ack)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !hook_client_ack
            .machines()
            .unwrap()
            .iter()
            .any(|m| m.name == machine && m.is_connected())
        {
            assert!(Instant::now() < deadline, "far2 never connected in post-ack hook");
            std::thread::sleep(Duration::from_millis(25));
        }
    })));
    ctrl_b
        .send(SendMessageParams {
            target_id: drop_id.to_owned(),
            message: post_ack_msg.to_owned(),
            no_header: true,
            ..Default::default()
        })
        .expect("post-ack rebind should still complete delivery cleanly");
    ctrl_b.set_after_remote_ack_hook(None);
    let far1_inbox_key = tempest_control::inbox::scoped_key(&tempest_control::inbox::InboxScope {
        agent_id: drop_id,
        worktree: &remote_worktree,
        address: &drop_term.address,
        machine_id: Some(&far1_machine.id),
        instance: Some(drop_inst),
        created_ms: drop_term.created_ms,
    });
    let far1_inbox_msgs = tempest_control::inbox::read(&paths, &far1_inbox_key);
    assert!(
        far1_inbox_msgs.iter().any(|m| m.text == post_ack_msg),
        "post-ack bookkeeping must record under far1's verified core_id inbox key: {far1_inbox_msgs:?}"
    );
    let far1_drop_now = far1_client.get(&drop_short).unwrap();
    assert_eq!(
        far1_drop_now.labels.get(tempest_hc::labels::SENDER).map(String::as_str),
        Some(sender_b_id),
        "far1 terminal must carry canonical tempest.sender = sender_b"
    );
    let far2_decoy_now = far2_client.get(&far2_same_short).unwrap();
    assert!(
        !far2_decoy_now.labels.contains_key(tempest_hc::labels::SENDER),
        "post-ack alias rebind must NEVER stamp tempest.sender on far2: {:?}",
        far2_decoy_now.labels
    );

    // Reconnect `far1` and verify `lastSenderAgentId` and `reply()` switched to `sender_b`.
    scratch.client.remove_machine(machine).unwrap();
    scratch
        .client
        .add_machine_via(&format!("sh {}", link1.display()), machine, Some(&far1_name))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !scratch.client.machines().unwrap().iter().any(|m| m.name == machine && m.is_connected())
    {
        assert!(Instant::now() < deadline, "far1 never reconnected after step 3d");
        std::thread::sleep(Duration::from_millis(25));
    }
    let drop_info_b = ctrl_b
        .agents(None, true)
        .unwrap()
        .into_iter()
        .find(|a| a.id == drop_id)
        .expect("drop_id must be listed after sender_b");
    assert_eq!(drop_info_b.last_sender_agent_id.as_deref(), Some(sender_b_id));
    let reply_b = ctrl_remote_reply
        .reply("REPLY_TO_BETA".to_owned(), None, true, true)
        .expect("reply after sender_b must succeed");
    assert_eq!(reply_b.target_id, sender_b_id, "reply must switch from sender_a to sender_b");

    // 3e. Raw / no-Enter remote send with a real sender:
    //     - Normal non-rebound raw send updates `tempest.sender` on `far1` via
    //       the verified core-bound helper.
    //     - Rebinding right after the byte write MUST NOT label `far2`'s
    //       same-address terminal by alias!
    ctrl_a
        .send(SendMessageParams {
            target_id: drop_id.to_owned(),
            message: "raw-no-enter-ok".to_owned(),
            no_header: true,
            raw: true,
            enter: Some(false),
            ..Default::default()
        })
        .expect("normal raw no-enter remote send should succeed");
    assert_eq!(
        far1_client
            .get(&drop_short)
            .unwrap()
            .labels
            .get(tempest_hc::labels::SENDER)
            .map(String::as_str),
        Some(sender_a_id),
        "raw/no-Enter remote send must update canonical tempest.sender on verified far1"
    );

    let hook_client_raw = scratch.client.clone();
    let link2_cmd_raw = format!("sh {}", link2.display());
    let far2_name_raw = far2_name.clone();
    ctrl_b.set_after_remote_ack_hook(Some(std::sync::Arc::new(move || {
        hook_client_raw.remove_machine(machine).unwrap();
        hook_client_raw.add_machine_via(&link2_cmd_raw, machine, Some(&far2_name_raw)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !hook_client_raw
            .machines()
            .unwrap()
            .iter()
            .any(|m| m.name == machine && m.is_connected())
        {
            assert!(Instant::now() < deadline, "far2 never connected in raw post-write hook");
            std::thread::sleep(Duration::from_millis(25));
        }
    })));
    ctrl_b
        .send(SendMessageParams {
            target_id: drop_id.to_owned(),
            message: "raw-no-enter-rebind".to_owned(),
            no_header: true,
            raw: true,
            enter: Some(false),
            ..Default::default()
        })
        .expect("raw no-enter remote send should complete");
    ctrl_b.set_after_remote_ack_hook(None);
    let far2_decoy_after_raw = far2_client.get(&far2_same_short).unwrap();
    assert!(
        !far2_decoy_after_raw.labels.contains_key(tempest_hc::labels::SENDER),
        "raw/no-Enter rebind after byte write must NEVER label far2: {:?}",
        far2_decoy_after_raw.labels
    );
    // Clean up local senders and far2's temporary same-short terminal before step 4.
    let _ = scratch.client.kill(&sender_a_term.address);
    let _ = scratch.client.kill(&sender_b_term.address);
    let _ = far2_client.kill(&far2_same_short);

    // 4. Rebind AFTER helper creation and BEFORE `attach_checked`, with a LIVE
    //    decoy terminal at the EXACT SAME short address on `far2`: cleanup
    //    must NEVER call `hc.kill` by mutable alias/tN, so the live decoy
    //    survives untouched!
    scratch.client.remove_machine(machine).unwrap();
    scratch
        .client
        .add_machine_via(&format!("sh {}", link1.display()), machine, Some(&far1_name))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let far1_machine_again = loop {
        if let Ok(ms) = scratch.client.machines()
            && let Some(m) = ms.into_iter().find(|m| m.name == machine && m.is_connected())
        {
            break m;
        }
        assert!(Instant::now() < deadline, "far1 never reconnected");
        std::thread::sleep(Duration::from_millis(25));
    };
    let decoy_short_slot = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
    let decoy_short_hook = decoy_short_slot.clone();
    let far2_hook = far2_client.clone();
    let hook_client2 = scratch.client.clone();
    let link2_cmd2 = format!("sh {}", link2.display());
    let far2_name_hook2 = far2_name.clone();
    ctrl.set_before_helper_attach_hook(Some(std::sync::Arc::new(move |helper_addr| {
        let want_short = helper_addr.split_once('/').unwrap().1.to_owned();
        let decoy_prog = r#"import sys, tty
tty.setcbreak(0)
sys.stdout.write('DECOY_ALIVE\n')
sys.stdout.flush()
while True:
    ch = sys.stdin.buffer.read(1)
    if not ch:
        break
    sys.stdout.write('DECOY_GOT:' + repr(ch) + '\n')
    sys.stdout.flush()
"#;
        let mut matched = false;
        for _ in 0..12 {
            let t = far2_hook
                .run(tempest_hc::RunParams {
                    argv: vec!["python3".into(), "-c".into(), decoy_prog.into()],
                    cwd: Some("/tmp".into()),
                    cols: 80,
                    rows: 24,
                    ..Default::default()
                })
                .unwrap();
            if t.address == want_short {
                matched = true;
                break;
            }
            let _ = far2_hook.kill(&t.address);
        }
        assert!(matched, "could not allocate decoy on far2 at same short address {want_short}");
        let dl = Instant::now() + Duration::from_secs(5);
        while !far2_hook.read(&want_short, 20).unwrap_or_default().contains("DECOY_ALIVE") {
            assert!(Instant::now() < dl, "decoy never printed DECOY_ALIVE");
            std::thread::sleep(Duration::from_millis(25));
        }
        *decoy_short_hook.lock().unwrap() = Some(want_short);
        // Rebind alias to `far2` BEFORE `attach_checked` runs!
        hook_client2.remove_machine(machine).unwrap();
        hook_client2.add_machine_via(&link2_cmd2, machine, Some(&far2_name_hook2)).unwrap();
        let dl = Instant::now() + Duration::from_secs(10);
        while !hook_client2
            .machines()
            .unwrap()
            .iter()
            .any(|m| m.name == machine && m.is_connected())
        {
            assert!(Instant::now() < dl, "far2 never connected in before_helper_attach_hook");
            std::thread::sleep(Duration::from_millis(25));
        }
    })));
    let attach_rebind_err = ctrl
        .send(SendMessageParams {
            target_id: drop_id.to_owned(),
            message: secret_marker.to_owned(),
            no_header: true,
            expected_address: Some(drop_term.address.clone()),
            expected_worktree: Some(remote_worktree.clone()),
            expected_kind: Some("claude".to_owned()),
            expected_machine_target: Some(far1_machine_again.target.clone()),
            expected_machine_id: Some(far1_machine_again.id.clone()),
            expected_instance: Some(drop_inst.to_owned()),
            expected_created_ms: Some(drop_term.created_ms),
            ..Default::default()
        })
        .unwrap_err();
    ctrl.set_before_helper_attach_hook(None);
    assert_eq!(
        attach_rebind_err.code, "target_changed",
        "unexpected post-helper rebind error: {attach_rebind_err:?}"
    );
    let decoy_short = decoy_short_slot.lock().unwrap().clone().expect("hook must have run");
    std::thread::sleep(Duration::from_millis(200));
    let decoy_info = far2_client.get(&decoy_short).expect("decoy must still exist on far2");
    assert!(
        decoy_info.is_live(),
        "helper cleanup must NEVER kill same-address live decoy on replacement host: {decoy_info:?}"
    );
    let decoy_screen = far2_client.read(&decoy_short, 40).unwrap_or_default();
    assert!(
        decoy_screen.contains("DECOY_ALIVE")
            && !decoy_screen.contains("DECOY_GOT:")
            && !decoy_screen.contains(secret_marker)
            && !decoy_screen.contains("ABORT"),
        "replacement host decoy must receive ZERO input on helper mismatch: {decoy_screen:?}"
    );

    // 5. `Control::wait` with an unresolved caller ID must NOT read the
    //    ambiguous legacy unscoped inbox file (`inbox/<ghost>.jsonl`).
    let wait_target_id = "wait-target-local";
    let wait_target = scratch
        .client
        .run(tempest_hc::RunParams {
            argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
            cwd: Some("/tmp".into()),
            labels: std::collections::BTreeMap::from([
                (tempest_hc::labels::OWNER.to_owned(), "1".to_owned()),
                (tempest_hc::labels::TERMINAL.to_owned(), wait_target_id.to_owned()),
                (tempest_hc::labels::WORKTREE.to_owned(), "/tmp".to_owned()),
                (tempest_hc::labels::KIND.to_owned(), "claude".to_owned()),
            ]),
            cols: 80,
            rows: 24,
            ..Default::default()
        })
        .unwrap();
    let ghost_caller = "unresolved-caller-ghost";
    tempest_control::inbox::append(
        &paths,
        ghost_caller,
        &tempest_control::types::InboxMessage {
            id: "legacy-ghost-msg".to_owned(),
            from_agent_id: Some(wait_target_id.to_owned()),
            from_kind: Some(tempest_control::types::AgentKind::Claude),
            from_worktree_name: None,
            text: "spoofed-legacy-reply".to_owned(),
            received_at: "2099-01-01T00:00:00.000Z".to_owned(),
            status: tempest_control::types::InboxStatus::Delivered,
            delivery_method: tempest_control::types::Delivery::Immediate,
            delivered_at: Some("2099-01-01T00:00:00.000Z".to_owned()),
        },
    )
    .unwrap();
    let mut ghost_ctrl = Control::new(
        scratch.client.clone(),
        paths,
        Caller { agent_id: Some(ghost_caller.to_owned()), ..Default::default() },
    );
    ghost_ctrl.poll = Duration::from_millis(50);
    let waited = ghost_ctrl
        .wait(
            wait_target_id,
            tempest_control::types::WaitTarget::Message,
            Some(Duration::from_millis(250)),
        )
        .unwrap();
    assert_eq!(
        waited.status,
        tempest_control::types::WaitStatus::Timeout,
        "unresolved caller must never match ambiguous legacy unscoped inbox: {waited:?}"
    );

    let _ = scratch.client.kill(&wait_target.address);
    let _ = scratch.client.remove_machine(machine);
    let _ = far1_client.stop_server();
    let _ = far2_client.stop_server();
}

#[test]
fn keep_local_agent_scope_ignores_remote_same_path_and_archive_lock_blocks_launch() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let hc_bin = tempest_core::config::PathResolver::default().resolve("hc", None).unwrap();
    let far_root = tempfile::Builder::new().prefix("tck").tempdir_in("/tmp").unwrap();
    let far_name = format!("far-keep-{}", std::process::id());
    // Stops the core however the test ends.
    let _far_core = ScratchCore::watch_far(&hc_bin, &far_name, far_root.path(), &scratch._core);
    let started_far = std::process::Command::new(&hc_bin)
        .args(["server", "start"])
        .env("HC_SESSION", &far_name)
        .env("XDG_STATE_HOME", far_root.path())
        .env_remove("XDG_RUNTIME_DIR")
        .env("HC_SOCKET", tempest_hc::scratch_socket(far_root.path(), &far_name))
        .output()
        .unwrap();
    assert!(started_far.status.success());
    let far_socket =
        far_root.path().join("herdr-core").join(&far_name).join(format!("{far_name}.sock"));
    let deadline = Instant::now() + Duration::from_secs(10);
    let far_client = loop {
        match HcClient::connect_socket(&far_socket) {
            Ok(client) => break client,
            Err(error) => assert!(Instant::now() < deadline, "{error}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let link = far_root.path().join("link.sh");
    std::fs::write(
        &link,
        format!(
            "unset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\nXDG_STATE_HOME={} HC_SOCKET={} exec sh -c \"$1\"\n",
            far_root.path().display(),
            tempest_hc::scratch_socket(far_root.path(), &far_name).display(),
        ),
    )
    .unwrap();
    let far_machine = "keepbox";
    scratch
        .client
        .add_machine_via(&format!("sh {}", link.display()), far_machine, Some(&far_name))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if scratch
            .client
            .machines()
            .is_ok_and(|ms| ms.iter().any(|m| m.name == far_machine && m.is_connected()))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    // Set up a real local repo + stand-in claude binary in scratch data.
    let data = scratch.dir.path().join("data");
    let repo = scratch.dir.path().join("repo");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.name", "Test"],
        &["config", "user.email", "t@example.com"],
        &["config", "commit.gpgsign", "false"],
    ] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );
    }
    std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["add", "-A"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );
    let fake_claude = scratch.dir.path().join("fake-claude.sh");
    std::fs::write(&fake_claude, "#!/bin/sh\nsleep 30\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let paths = Paths::new(&data);
    let wt_path = repo.canonicalize().unwrap().to_string_lossy().into_owned();
    std::fs::write(
        paths.config_file(),
        serde_json::json!({
            "agents": { "claude": { "binaryPath": fake_claude } }
        })
        .to_string(),
    )
    .unwrap();
    let mut mgr = tempest_core::worktree::WorktreeManager::load(
        paths.clone(),
        tempest_core::config::PathResolver::default(),
        &|_| false,
    );
    mgr.add_repo(&wt_path).unwrap();

    let shared_agent_id = "shared-keep-agent";
    // 1. Start a federated REMOTE terminal carrying the EXACT same local worktree path.
    let remote_term = scratch
        .client
        .run(tempest_hc::RunParams {
            argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
            cwd: Some("/tmp".into()),
            labels: std::collections::BTreeMap::from([
                (tempest_hc::labels::OWNER.to_owned(), "1".to_owned()),
                (tempest_hc::labels::TERMINAL.to_owned(), shared_agent_id.to_owned()),
                (tempest_hc::labels::WORKTREE.to_owned(), wt_path.clone()),
                (tempest_hc::labels::KIND.to_owned(), "claude".to_owned()),
                (tempest_hc::labels::STATUS.to_owned(), "working".to_owned()),
            ]),
            cols: 80,
            rows: 24,
            on: Some(far_machine.into()),
            ..Default::default()
        })
        .unwrap();
    assert!(remote_term.address.contains('/'));

    let mut ctrl = Control::new(scratch.client.clone(), paths.clone(), Caller::default());
    assert!(
        !ctrl.has_live_local_agent_in_worktree(&wt_path).unwrap(),
        "remote federated terminal sharing the same path must NOT match local cleanup scope"
    );

    // 2. Start a LOCAL live agent in the same worktree (even marked `idle` and
    //    sharing the remote agent's terminal ID).
    let local_term = scratch
        .client
        .run(tempest_hc::RunParams {
            argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
            cwd: Some(wt_path.clone()),
            labels: std::collections::BTreeMap::from([
                (tempest_hc::labels::OWNER.to_owned(), "1".to_owned()),
                (tempest_hc::labels::TERMINAL.to_owned(), shared_agent_id.to_owned()),
                (tempest_hc::labels::WORKTREE.to_owned(), wt_path.clone()),
                (tempest_hc::labels::KIND.to_owned(), "claude".to_owned()),
                (tempest_hc::labels::STATUS.to_owned(), "idle".to_owned()),
            ]),
            cols: 80,
            rows: 24,
            ..Default::default()
        })
        .unwrap();
    assert!(
        ctrl.has_live_local_agent_in_worktree(&wt_path).unwrap(),
        "any live local coding agent (even idle) must fail closed for local cleanup"
    );

    // 3. Stop the local terminal; remote terminal stays alive and local check clears.
    scratch.client.kill(&local_term.address).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while ctrl.has_live_local_agent_in_worktree(&wt_path).unwrap() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!ctrl.has_live_local_agent_in_worktree(&wt_path).unwrap());
    let remote_still_live = scratch
        .client
        .list_all(&std::collections::BTreeMap::from([(
            tempest_hc::labels::OWNER.to_owned(),
            "1".to_owned(),
        )]))
        .unwrap()
        .into_iter()
        .any(|t| t.address == remote_term.address && t.is_live());
    assert!(remote_still_live, "remote terminal must remain untouched");

    // 4. While Keep holds the exclusive per-worktree archive lock, `Control::launch`
    //    into that worktree is refused with `worktree_archiving`.
    let archive_lock =
        tempest_core::fan_out::acquire_worktree_archive_lock(&paths, &wt_path).unwrap();
    let blocked = ctrl
        .launch(LaunchAgentParams {
            agent: Some(AgentKind::Claude),
            worktree: Some(wt_path.clone()),
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(code(blocked), "worktree_archiving");

    // 5. Releasing the archive lock allows `Control::launch` to succeed, and
    //    `has_live_local_agent_in_worktree` immediately observes the new agent.
    drop(archive_lock);
    let launched = ctrl
        .launch(LaunchAgentParams {
            agent: Some(AgentKind::Claude),
            worktree: Some(wt_path.clone()),
            ..Default::default()
        })
        .unwrap();
    assert!(ctrl.has_live_local_agent_in_worktree(&wt_path).unwrap());

    // Cleanup
    for t in scratch
        .client
        .list_all(&std::collections::BTreeMap::from([(
            tempest_hc::labels::TERMINAL.to_owned(),
            launched.id,
        )]))
        .unwrap_or_default()
    {
        let _ = scratch.client.kill(&t.address);
    }
    let _ = scratch.client.kill(&remote_term.address);
    let _ = scratch.client.remove_machine(far_machine);
    let _ = far_client.stop_server();
}

#[cfg(unix)]
#[test]
fn remote_multiline_ambiguous_disconnect_preserves_staged_file() {
    use std::os::unix::fs::PermissionsExt as _;

    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let real_hc = tempest_core::config::PathResolver::default().resolve("hc", None).unwrap();
    let far_root = tempfile::Builder::new().prefix("tca").tempdir_in("/tmp").unwrap();
    let far_home = far_root.path().join("home");
    let far_bin = far_root.path().join("bin");
    std::fs::create_dir_all(&far_home).unwrap();
    std::fs::create_dir_all(&far_bin).unwrap();
    std::fs::set_permissions(&far_home, std::fs::Permissions::from_mode(0o700)).unwrap();

    // Stub `hc` placed first in `far_name` server's PATH so ephemeral helpers
    // spawned on `ambigbox` find it: proxies `hello` and `terminal.get` to real
    // `hc connect`, forwards `terminal.send` so the pointer ACTUALLY reaches
    // the agent, then exits immediately WITHOUT returning the JSON-RPC
    // acknowledgement (simulating a mid-ack disconnect).
    let stub_hc = far_bin.join("hc");
    let stub_script = format!(
        r#"#!/usr/bin/env python3
import json, os, subprocess, sys
real_hc = {real_hc:?}
if len(sys.argv) < 2 or sys.argv[1] != "connect":
    os.execv(real_hc, [real_hc] + sys.argv[1:])
proc = subprocess.Popen(
    [real_hc, "connect"],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    bufsize=0,
)
for raw in sys.stdin.buffer:
    req = json.loads(raw.decode("utf-8"))
    proc.stdin.write(raw)
    proc.stdin.flush()
    reply = proc.stdout.readline()
    if req.get("method") == "terminal.send":
        # Pointer was delivered by real `hc connect`, now drop connection before ack!
        sys.exit(0)
    sys.stdout.buffer.write(reply)
    sys.stdout.buffer.flush()
"#,
        real_hc = real_hc.to_string_lossy()
    );
    std::fs::write(&stub_hc, stub_script).unwrap();
    std::fs::set_permissions(&stub_hc, std::fs::Permissions::from_mode(0o755)).unwrap();

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let far_path_env = format!("{}:{orig_path}", far_bin.display());
    let far_name = format!("far-ambig-{}", std::process::id());
    // Stops the core however the test ends.
    let _far_core = ScratchCore::watch_far(&real_hc, &far_name, far_root.path(), &scratch._core);
    let started_far = std::process::Command::new(&real_hc)
        .args(["server", "start"])
        .env("HC_SESSION", &far_name)
        .env("XDG_STATE_HOME", far_root.path())
        .env("HOME", &far_home)
        .env("PATH", &far_path_env)
        .env_remove("XDG_RUNTIME_DIR")
        .env("HC_SOCKET", tempest_hc::scratch_socket(far_root.path(), &far_name))
        .output()
        .unwrap();
    assert!(started_far.status.success());
    let far_socket =
        far_root.path().join("herdr-core").join(&far_name).join(format!("{far_name}.sock"));
    let deadline = Instant::now() + Duration::from_secs(10);
    let far_client = loop {
        match HcClient::connect_socket(&far_socket) {
            Ok(client) => break client,
            Err(error) => assert!(Instant::now() < deadline, "{error}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    };

    // Federation link uses original PATH (`real_hc`) so `hc connect` federation works,
    // while terminals launched inside `far_name` inherit `far_path_env` (`stub_hc`).
    let link = far_root.path().join("link.sh");
    std::fs::write(
        &link,
        format!(
            "unset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\nHOME={} XDG_STATE_HOME={} HC_SOCKET={} exec sh -c \"$1\"\n",
            far_home.display(),
            far_root.path().display(),
            tempest_hc::scratch_socket(far_root.path(), &far_name).display(),
        ),
    )
    .unwrap();
    let machine = "ambigbox";
    scratch
        .client
        .add_machine_via(&format!("sh {}", link.display()), machine, Some(&far_name))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let far_machine = loop {
        if let Ok(ms) = scratch.client.machines()
            && let Some(m) = ms.into_iter().find(|m| m.name == machine && m.is_connected())
        {
            break m;
        }
        assert!(Instant::now() < deadline, "ambigbox never connected");
        std::thread::sleep(Duration::from_millis(50));
    };

    let paths = Paths::new(scratch.dir.path());
    let remote_worktree = format!("ssh://{machine}/tmp");
    let agent_id = "ambig-agent";
    let agent_inst = "inst-ambig";
    let prog = r#"import sys, tty
tty.setcbreak(0)
sys.stdout.write('AMBIG_READY\n')
sys.stdout.flush()
buf = b''
while True:
    ch = sys.stdin.buffer.read(1)
    if not ch:
        break
    buf += ch
    if ch in (b'\r', b'\n'):
        sys.stdout.write('\nAMBIG_GOT:' + repr(buf) + '\n')
        sys.stdout.flush()
        buf = b''
"#;
    let term = scratch
        .client
        .run(tempest_hc::RunParams {
            argv: vec!["python3".into(), "-c".into(), prog.into()],
            cwd: Some("/tmp".into()),
            labels: std::collections::BTreeMap::from([
                (tempest_hc::labels::OWNER.to_owned(), "1".to_owned()),
                (tempest_hc::labels::TERMINAL.to_owned(), agent_id.to_owned()),
                (tempest_hc::labels::WORKTREE.to_owned(), remote_worktree.clone()),
                (tempest_hc::labels::KIND.to_owned(), "claude".to_owned()),
                (tempest_hc::labels::INSTANCE.to_owned(), agent_inst.to_owned()),
            ]),
            cols: 80,
            rows: 24,
            on: Some(machine.into()),
            ..Default::default()
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !scratch.client.read(&term.address, 20).unwrap_or_default().contains("AMBIG_READY") {
        assert!(Instant::now() < deadline, "ambig terminal never started");
        std::thread::sleep(Duration::from_millis(25));
    }

    let mut ctrl = Control::new(scratch.client.clone(), paths, Caller::default());
    let body = "AMBIG_LINE_1\nAMBIG_LINE_2";
    let err = ctrl
        .send(SendMessageParams {
            target_id: agent_id.to_owned(),
            message: body.to_owned(),
            no_header: true,
            expected_address: Some(term.address.clone()),
            expected_worktree: Some(remote_worktree.clone()),
            expected_kind: Some("claude".to_owned()),
            expected_machine_target: Some(far_machine.target.clone()),
            expected_machine_id: Some(far_machine.id.clone()),
            expected_instance: Some(agent_inst.to_owned()),
            expected_created_ms: Some(term.created_ms),
            ..Default::default()
        })
        .unwrap_err();
    assert!(
        err.message.contains("Delivery status unknown"),
        "expected ambiguous delivery error, got: {err:?}"
    );

    // The agent DID receive the pointer line, and the staged message file MUST
    // still exist on disk with the exact body so the agent can read it!
    let deadline = Instant::now() + Duration::from_secs(5);
    let out = loop {
        let s = scratch.client.read(&term.address, 40).unwrap_or_default();
        if s.contains("Please read and follow the instructions in ") {
            break s;
        }
        assert!(Instant::now() < deadline, "agent never received pointer: {s:?}");
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(out.contains("AMBIG_GOT:"), "out={out:?}");
    let msgs_dir = far_home.join(".local/share/tempest/messages");
    let staged: Vec<_> =
        std::fs::read_dir(&msgs_dir).unwrap().filter_map(Result::ok).map(|e| e.path()).collect();
    assert_eq!(
        staged.len(),
        1,
        "ambiguous post-dispatch disconnect MUST preserve the staged file on disk"
    );
    assert_eq!(std::fs::read_to_string(&staged[0]).unwrap(), body);

    let _ = scratch.client.kill(&term.address);
    let _ = scratch.client.remove_machine(machine);
    let _ = far_client.stop_server();
}

#[test]
fn launch_and_create_worktree_persist_notify_on_complete_label() {
    use std::collections::BTreeMap;
    use tempest_hc::labels;

    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let mut control = scratch.control(None);

    // Default launch keeps completion notifications enabled and omits the label.
    let loud = control
        .launch(LaunchAgentParams {
            agent: Some(AgentKind::Claude),
            label: Some("Loud".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(loud.notify_on_complete);

    // Explicit `notify_on_complete: Some(false)` stamps `tempest.notify-on-complete = "0"`.
    let quiet = control
        .launch(LaunchAgentParams {
            agent: Some(AgentKind::Codex),
            label: Some("Code Review".into()),
            notify_on_complete: Some(false),
            ..Default::default()
        })
        .unwrap();
    assert!(!quiet.notify_on_complete);

    // `create_worktree` forwards `notify_on_complete: Some(false)` to its launched agent.
    let created = control
        .create_worktree(CreateWorktreeParams {
            name: "quiet-review".into(),
            agent: Some(AgentKind::Claude),
            notify_on_complete: Some(false),
            ..Default::default()
        })
        .unwrap();
    let wt_agent = created.agent.expect("agent launched in new worktree");
    assert!(!wt_agent.notify_on_complete);

    // `list_agents` and herdr-core terminal labels both reflect the flag.
    let agents = control.agents(None, true).unwrap();
    let find_agent = |id: &str| agents.iter().find(|a| a.id == id).expect("agent listed");
    assert!(find_agent(&loud.id).notify_on_complete);
    assert!(!find_agent(&quiet.id).notify_on_complete);
    assert!(!find_agent(&wt_agent.id).notify_on_complete);

    let terminals = scratch.client.list(&BTreeMap::new()).unwrap();
    let find_term = |id: &str| {
        terminals
            .iter()
            .find(|t| t.labels.get(labels::TERMINAL).map(String::as_str) == Some(id))
            .expect("terminal in hc")
    };
    assert_eq!(find_term(&loud.id).labels.get(labels::NOTIFY_ON_COMPLETE), None);
    assert_eq!(
        find_term(&quiet.id).labels.get(labels::NOTIFY_ON_COMPLETE).map(String::as_str),
        Some("0")
    );
    assert_eq!(
        find_term(&wt_agent.id).labels.get(labels::NOTIFY_ON_COMPLETE).map(String::as_str),
        Some("0")
    );
}

#[test]
fn create_worktree_omlx_prevalidates_before_creating_checkout() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    // Point `omlxPath` at a non-existent binary BEFORE constructing `Control`
    // so `WorktreeManager::load` reads the override (rather than a cached config)
    // even on machines where oMLX is installed.
    let paths = Paths::new(scratch.dir.path().join("data"));
    let mut cfg = tempest_core::config::AppConfig::load(&paths);
    cfg.omlx_path = Some("/nonexistent/omlx-cli-missing".into());
    cfg.save(&paths).unwrap();

    let mut control = scratch.control(None);
    let wt_before = control.worktrees(None).unwrap();

    let err = control
        .create_worktree(CreateWorktreeParams {
            name: "should-not-exist".into(),
            agent: Some(AgentKind::Claude),
            omlx: true,
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(err.code, "command_build_failed");
    assert_eq!(
        control.worktrees(None).unwrap().len(),
        wt_before.len(),
        "failed oMLX pre-validation must not leave a worktree checkout behind"
    );

    // Invalid model name is also rejected before creating a checkout.
    let err = control
        .create_worktree(CreateWorktreeParams {
            name: "bad-model-wt".into(),
            agent: Some(AgentKind::Claude),
            omlx: true,
            model: Some("-bad-flag".into()),
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(err.code, "bad_request");
    assert_eq!(
        control.worktrees(None).unwrap().len(),
        wt_before.len(),
        "invalid oMLX model must not leave a worktree checkout behind"
    );
}

/// The worktree is made and its agent then cannot be started: whoever asked is
/// told that nothing runs there, and where the worktree is all the same.
#[test]
fn a_worktree_whose_agent_cannot_be_started_is_told_of_with_the_reason() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let paths = Paths::new(scratch.dir.path().join("data"));
    let mut config = tempest_core::config::AppConfig::load(&paths);
    config.claude_path = Some("/nonexistent/claude".into());
    config.save(&paths).unwrap();

    let made = scratch
        .control(None)
        .create_worktree(CreateWorktreeParams {
            name: "one".into(),
            agent: Some(AgentKind::Claude),
            ..Default::default()
        })
        .unwrap();
    assert!(Path::new(&made.worktree.path).is_dir());
    assert!(made.agent.is_none());
    let reason = made.launch_error.expect("why there is no agent");
    assert!(reason.contains("claude"), "{reason}");

    // The command line prints both, and still exits with an error.
    let run = |line: &str| {
        let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut input: &[u8] = b"";
        let mut io = tempest_control::cli::Io { out: &mut out, err: &mut err, stdin: &mut input };
        let mut connect = || Ok(scratch.control(None));
        let code = tempest_control::cli::run(&args, &mut io, &mut connect);
        (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    };
    let path_of = |name: &str| {
        let listed = scratch.control(None).worktrees(None).unwrap();
        listed.into_iter().find(|worktree| worktree.name == name).expect(name).path
    };
    let (exit, out, err) = run("worktree create two --agent claude");
    let path = path_of("two");
    assert_eq!(exit, 1, "{out}");
    assert!(out.contains(&format!("  path: {path}\n")) && !out.contains("rror"), "{out}");
    let told_so = format!("Error: The worktree was created at {path}, but the agent could not be");
    assert!(err.starts_with(&told_so) && err.contains(&reason), "{err}");

    let told = |answer: &serde_json::Value, name: &str| {
        let path = path_of(name);
        assert_eq!(answer["ok"], false, "{answer}");
        assert_eq!(answer["code"], "agent_launch_failed");
        assert_eq!(answer["exitCode"], 1);
        assert_eq!(answer["launchError"], reason.as_str());
        assert_eq!(answer["worktree"]["path"], path.as_str());
        assert_eq!(answer["workspace"], answer["worktree"], "also under its old name");
        assert!(answer.get("agent").is_none(), "{answer}");
        let error = answer["error"].as_str().unwrap();
        assert!(error.contains(&path) && error.contains(&reason), "{error}");
    };
    let (exit, out, err) = run("worktree create three --agent claude --json");
    assert_eq!((exit, err.as_str()), (1, ""), "{out}");
    told(&serde_json::from_str(&out).unwrap(), "three");

    // So does the MCP tool, whose answer is an error too.
    let mut connect = || Ok(scratch.control(None));
    let mut server = tempest_control::mcp::Server {
        config: None,
        pages: &scratch.dir.path().join("pages"),
        host_machine: None,
        browser: None,
        reviews: None,
        connect: &mut connect,
    };
    let mut call = |arguments: serde_json::Value| {
        let request = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "create_worktree", "arguments": arguments },
        });
        let result = server.handle(&request).unwrap()["result"].take();
        let text = result["content"][0]["text"].as_str().unwrap();
        (result["isError"] == true, serde_json::from_str::<serde_json::Value>(text).unwrap())
    };
    let (failed, answer) = call(serde_json::json!({ "name": "four", "agent": "claude" }));
    assert!(failed, "{answer}");
    told(&answer, "four");

    // With no agent asked for there is nothing to fail.
    let (failed, answer) = call(serde_json::json!({ "name": "five" }));
    assert!(!failed, "{answer}");
    assert!(answer.get("ok").is_none() && answer.get("launchError").is_none(), "{answer}");
    let (exit, _, err) = run("worktree create six");
    assert_eq!((exit, err.as_str()), (0, ""));
}

/// herdr-core starts the agent, but its answer is lost or makes no sense:
/// whoever asked is told that it may be running, and as which agent.
#[test]
fn an_agent_whose_launch_was_not_confirmed_is_said_to_maybe_run() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let running = || -> Vec<String> {
        let agents = scratch.control(None).agents(None, true).unwrap();
        agents.into_iter().map(|agent| agent.id).collect()
    };
    let through = |socket: &Path| {
        let client = HcClient::connect_socket(socket).unwrap();
        let caller = Caller { cwd: scratch.repo(), ..Default::default() };
        Control::new(client, Paths::new(scratch.dir.path().join("data")), caller)
    };

    // A fan-out run keeps it with the contestant.
    let mut control = through(&scratch._core.spoiling_launch_answers(Spoilt::Unreadable));
    let spec = |agent| tempest_core::fan_out::ContestantSpec::new(agent, None, None);
    let run = control
        .fan_out(FanOutParams {
            prompt: "go".into(),
            contestants: vec![spec(AgentKind::Claude), spec(AgentKind::Codex)],
            ..Default::default()
        })
        .unwrap();
    let now = running();
    assert_eq!(now.len(), 2);
    for contestant in &run.contestants {
        let error = contestant.launch_error.as_deref().unwrap();
        assert!(now.iter().any(|agent| error.contains(&format!("look for {agent} "))), "{error}");
    }
    // One that ends early gives no run, so its error has it. Something is in the
    // way of the second worktree.
    let worktrees = Path::new(&run.contestants[0].worktree_path).parent().unwrap();
    std::fs::create_dir_all(worktrees.join("cut-codex/taken")).unwrap();
    let error = control
        .fan_out(FanOutParams {
            prompt: "go".into(),
            name: Some("cut".into()),
            contestants: vec![spec(AgentKind::Claude), spec(AgentKind::Codex)],
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(error.code, "workspace_create_failed");
    assert!(error.agent_may_be_running && error.message.contains("\ncut-claude: "), "{error}");
    let started: Vec<String> = running().into_iter().filter(|id| !now.contains(id)).collect();
    assert_eq!(started.len(), 1);
    assert!(error.message.contains(&format!("look for {} ", started[0])), "{error}");

    for (number, how) in [Spoilt::Lost, Spoilt::Unreadable].into_iter().enumerate() {
        let socket = scratch._core.spoiling_launch_answers(how);
        let run = |line: &str| {
            let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
            let (mut out, mut err, mut stdin) = (Vec::new(), Vec::new(), &b""[..]);
            let mut io =
                tempest_control::cli::Io { out: &mut out, err: &mut err, stdin: &mut stdin };
            let mut connect = || Ok(through(&socket));
            let code = tempest_control::cli::run(&args, &mut io, &mut connect);
            (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
        };
        // The agent an error says to look for, which is there.
        let named = |error: &str| {
            assert!(error.contains("The agent may be running all the same"), "{error}");
            let id = error.split("look for ").nth(1).unwrap().split(' ').next().unwrap();
            assert!(running().iter().any(|agent| agent == id), "{error}");
        };

        let (exit, out, err) = run("agent launch claude");
        assert_eq!((exit, out.as_str()), (1, ""));
        named(&err);
        let (exit, out, _) = run("agent launch claude --json");
        let answer: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!((exit, &answer["agentMayBeRunning"]), (1, &true.into()), "{answer}");
        named(answer["error"].as_str().unwrap());

        let (exit, out, err) = run(&format!("worktree create text-{number} --agent claude"));
        assert_eq!(exit, 1);
        assert!(out.contains("  path: ") && !out.contains("rror"), "{out}");
        assert!(err.contains("it is not known whether the agent started in it"), "{err}");
        named(&err);
        let line = format!("worktree create json-{number} --agent claude --json");
        let answer: serde_json::Value = serde_json::from_str(&run(&line).1).unwrap();
        assert_eq!(answer["code"], "agent_launch_failed");
        assert_eq!(answer["agentMayBeRunning"], true);
        named(answer["launchError"].as_str().unwrap());
    }
}

/// Answers requests to archive a worktree in the app's place, one with each
/// of `verdicts`, and says what was asked.
fn stand_in_app(
    scratch: &Scratch,
    address: &str,
    verdicts: Vec<ArchiveVerdict>,
) -> std::thread::JoinHandle<Vec<ArchiveRequest>> {
    let client = HcClient::connect_socket(&scratch.socket).unwrap();
    let address = address.to_owned();
    std::thread::spawn(move || {
        let mut seen: Vec<ArchiveRequest> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        for verdict in verdicts {
            let request = loop {
                assert!(Instant::now() < deadline, "no request came");
                let labels = client.get(&address).unwrap().labels;
                let request = labels.get(tempest_hc::labels::ARCHIVE);
                let request = request.and_then(|label| from_label::<ArchiveRequest>(label));
                if let Some(request) =
                    request.filter(|request| seen.iter().all(|old| old.id != request.id))
                {
                    break request;
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            seen.push(request);
            let answer = to_label(&ArchiveAnswer { id: request.id, verdict });
            let answer = BTreeMap::from([(tempest_hc::labels::ARCHIVE_ANSWER.to_owned(), answer)]);
            client.label(&address, &answer).unwrap();
        }
        seen
    })
}

/// An answer still on the terminal tells the app that nobody read it, so it
/// counts nothing in it as told.
#[test]
fn an_answer_to_an_archive_request_stays_until_it_is_read() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let mut shell = scratch.control(None);
    let agent = launch(&mut shell, AgentKind::Claude, None);
    let address = shell.sessions().unwrap()[0].address.clone();
    let verdict = ArchiveVerdict::Unconfirmed {
        busy_tabs: Vec::new(),
        more_busy_tabs: 0,
        uncommitted_changes: true,
        changes_unknown: None,
        submodule_commits: false,
    };
    let answered = || {
        let labels = scratch.client.get(&address).unwrap().labels;
        labels.contains_key(tempest_hc::labels::ARCHIVE_ANSWER)
    };

    // herdr-core is lost while waiting for the app.
    let losing =
        scratch._core.spoiling_answers(|method| (method == "terminal.get").then_some(Spoilt::Lost));
    let app = stand_in_app(&scratch, &address, vec![verdict.clone(), verdict.clone()]);
    let lost =
        scratch.control_through(&losing, Some(&agent)).archive_worktree(false, false).unwrap_err();
    assert_ne!(lost.code, "app_not_answering");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !answered() {
        assert!(Instant::now() < deadline, "nobody read it, so it is there to stay");
        std::thread::sleep(Duration::from_millis(5));
    }

    // The next one is read, and taken off.
    assert!(!scratch.control(Some(&agent)).archive_worktree(false, false).unwrap().archiving);
    app.join().unwrap();
    assert!(!answered());

    // The app answers after the last look for it: just before the look that
    // finds what to take back.
    let client = HcClient::connect_socket(&scratch.socket).unwrap();
    let (looks, there) = (Mutex::new(0), address.clone());
    let late = scratch._core.spoiling_answers(move |method| {
        if method == "terminal.get" {
            let mut looks = looks.lock().unwrap();
            *looks += 1;
            if *looks == 2 {
                let request = client.get(&there).unwrap().labels;
                let request = from_label::<ArchiveRequest>(&request[tempest_hc::labels::ARCHIVE]);
                let answer = ArchiveAnswer { id: request.unwrap().id, verdict: verdict.clone() };
                let name = tempest_hc::labels::ARCHIVE_ANSWER.to_owned();
                client.label(&there, &BTreeMap::from([(name, to_label(&answer))])).unwrap();
            }
        }
        None
    });
    let mut inside = scratch.control_through(&late, Some(&agent));
    inside.app_wait = Duration::ZERO;
    assert_eq!(code(inside.archive_worktree(false, false).unwrap_err()), "app_not_answering");
    assert!(answered(), "nobody read it");
    let labels = scratch.client.get(&address).unwrap().labels;
    assert!(!labels.contains_key(tempest_hc::labels::ARCHIVE), "the request is taken back");
}

#[test]
fn an_agent_asks_the_app_to_archive_its_worktree() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let mut shell = scratch.control(None);
    let agent = launch(&mut shell, AgentKind::Claude, None);
    let address = shell.sessions().unwrap()[0].address.clone();
    let labels = || scratch.client.get(&address).unwrap().labels;
    let asked_nothing = || {
        let labels = labels();
        !labels.contains_key(tempest_hc::labels::ARCHIVE)
            && !labels.contains_key(tempest_hc::labels::ARCHIVE_ANSWER)
    };

    // Not from a terminal that is none of Tempest's.
    assert_eq!(code(shell.archive_worktree(false, false).unwrap_err()), "not_in_a_tab");
    assert!(asked_nothing());

    // With the app closed nobody answers. The request is taken back, so that
    // the app does not find it when it is opened.
    let mut inside = scratch.control(Some(&agent));
    inside.app_wait = Duration::from_millis(50);
    assert_eq!(code(inside.archive_worktree(true, true).unwrap_err()), "app_not_answering");
    assert!(asked_nothing());

    inside.app_wait = Duration::from_secs(30);
    let busy = BusyTab::new("Codex", Some("agent-2".into()), "working");
    let app = stand_in_app(
        &scratch,
        &address,
        vec![
            ArchiveVerdict::Unconfirmed {
                busy_tabs: vec![busy.clone()],
                more_busy_tabs: 2,
                uncommitted_changes: true,
                changes_unknown: None,
                submodule_commits: false,
            },
            ArchiveVerdict::Unconfirmed {
                busy_tabs: vec![busy.clone()],
                more_busy_tabs: 0,
                uncommitted_changes: false,
                changes_unknown: None,
                submodule_commits: false,
            },
            ArchiveVerdict::Unconfirmed {
                busy_tabs: vec![busy.clone()],
                more_busy_tabs: 0,
                uncommitted_changes: true,
                changes_unknown: Some(
                    "fatal: authentication failed: Bearer sample-value (https:\x1b[31m//build:s3cret@forge.test/config)"
                        .into(),
                ),
                submodule_commits: false,
            },
            // As an app from before these were hidden there answers.
            ArchiveVerdict::Unconfirmed {
                busy_tabs: vec![
                    BusyTab {
                        label: "deploy PASSWORD=orchid-4827".into(),
                        agent_id: Some("agent-2".into()),
                        doing: "working".into(),
                    },
                    BusyTab {
                        label: "retry orchid-4827".into(),
                        agent_id: None,
                        doing: "running orchid-4827".into(),
                    },
                ],
                more_busy_tabs: 0,
                uncommitted_changes: false,
                changes_unknown: None,
                submodule_commits: false,
            },
            // What only the worktree's path, or the other part of the answer, tells.
            ArchiveVerdict::Unconfirmed {
                busy_tabs: vec![BusyTab {
                    label: "build".into(),
                    agent_id: Some("lilac-7391".into()),
                    doing: "running TOKEN=maple-5826".into(),
                }],
                more_busy_tabs: 0,
                uncommitted_changes: true,
                changes_unknown: Some("PASSWORD=birch-6402 and maple-5826, lilac-7391".into()),
                submodule_commits: false,
            },
            ArchiveVerdict::Refused {
                reason: "it is the repository's own folder (Bearer refused-secret, lilac-7391)."
                    .into(),
            },
            ArchiveVerdict::Archiving,
        ],
    );
    let both = inside.archive_worktree(false, false).unwrap();
    assert!(!both.archiving && both.uncommitted_changes);
    assert_eq!(both.busy_tabs, [busy]);
    assert!(both.note.contains("2 more are not listed"), "{}", both.note);
    assert!(both.note.contains("confirm_busy=true and discard_changes=true"), "{}", both.note);
    assert!(both.note.contains("within 5 minutes"), "{}", both.note);
    assert!(!both.note.contains("did not count"), "{}", both.note);
    assert!(asked_nothing());
    // Only what is still in the way is asked about, but what was confirmed
    // has to be given again.
    let one = inside.archive_worktree(false, true).unwrap();
    assert!(!one.archiving && !one.uncommitted_changes);
    assert!(!one.note.contains("not committed"), "{}", one.note);
    assert!(one.note.contains("confirm_busy=true and discard_changes=true"), "{}", one.note);
    // A confirmation of what it had not been told of is said not to count, and
    // any secrets or escape sequences in `changes_unknown` are hidden from the note.
    let early = inside.archive_worktree(true, true).unwrap();
    assert!(!early.archiving && early.uncommitted_changes);
    assert!(early.note.contains("confirm_busy did not count for them"), "{}", early.note);
    for leaked in ["sample-value", "build:", "s3cret", "\x1b"] {
        assert!(!early.note.contains(leaked), "leaked {leaked:?} in: {}", early.note);
    }
    assert!(
        early.note.contains(
            "could not be told (fatal: authentication failed: Bearer … (https://…@forge.test/config))"
        ),
        "{}",
        early.note
    );
    assert!(early.note.contains("discard_changes did not count"), "{}", early.note);

    let older = inside.archive_worktree(false, false).unwrap().busy_tabs;
    assert!(!format!("{older:?}").contains("4827"), "{older:?}");
    assert!(older[0].label.starts_with("deploy ") && older[1].label.starts_with("retry "));
    assert_eq!(older[0].agent_id.as_deref(), Some("agent-2"));
    // The same terminal, in a worktree whose path tells one.
    let caller = Caller {
        agent_id: Some(agent.clone()),
        worktree_path: Some("/srv/PASSWORD=lilac-7391/app".into()),
        cwd: scratch.repo(),
        ..Default::default()
    };
    let client = HcClient::connect_socket(&scratch.socket).unwrap();
    let mut inside = Control::new(client, Paths::new(scratch.dir.path().join("data")), caller);
    inside.app_wait = Duration::from_secs(30);
    let older = inside.archive_worktree(false, false).unwrap();
    for told in ["7391", "5826", "6402"] {
        assert!(!format!("{older:?}").contains(told), "{told}: {older:?}");
    }

    let refused = inside.archive_worktree(true, false).unwrap_err();
    assert_eq!(refused.code, "cannot_archive");
    assert!(!refused.message.contains("refused-secret"), "{}", refused.message);
    assert_eq!(
        refused.message,
        "Nothing was archived: it is the repository's own folder (Bearer …, …)."
    );

    assert!(inside.archive_worktree(true, true).unwrap().archiving);
    let flags: Vec<_> = app
        .join()
        .unwrap()
        .into_iter()
        .map(|request| (request.confirm_busy, request.discard_changes))
        .collect();
    assert_eq!(
        flags,
        [
            (false, false),
            (false, true),
            (true, true),
            (false, false),
            (false, false),
            (true, false),
            (true, true)
        ]
    );

    // Its own terminal ending is an answer too: that is how archiving ends.
    let client = HcClient::connect_socket(&scratch.socket).unwrap();
    let ending = address.clone();
    let killer = std::thread::spawn(move || {
        while !client.get(&ending).unwrap().labels.contains_key(tempest_hc::labels::ARCHIVE) {
            std::thread::sleep(Duration::from_millis(5));
        }
        client.kill(&ending).unwrap();
    });
    assert!(inside.archive_worktree(true, true).unwrap().archiving);
    killer.join().unwrap();

    // One that gives up leaves alone what another call has asked since.
    let agent = launch(&mut shell, AgentKind::Claude, None);
    let address = shell.sessions().unwrap()[0].address.clone();
    let mut inside = scratch.control(Some(&agent));
    inside.app_wait = Duration::from_millis(500);
    let client = HcClient::connect_socket(&scratch.socket).unwrap();
    let theirs = to_label(&ArchiveRequest::new(true, true, 1));
    let (theirs_too, there) = (theirs.clone(), address.clone());
    let other = std::thread::spawn(move || {
        while !client.get(&there).unwrap().labels.contains_key(tempest_hc::labels::ARCHIVE) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let label = BTreeMap::from([(tempest_hc::labels::ARCHIVE.to_owned(), theirs_too)]);
        client.label(&there, &label).unwrap();
    });
    assert_eq!(code(inside.archive_worktree(false, false).unwrap_err()), "app_not_answering");
    other.join().unwrap();
    let left = scratch.client.get(&address).unwrap().labels;
    assert_eq!(left.get(tempest_hc::labels::ARCHIVE), Some(&theirs));

    // Folders on a host are not worktrees of this Mac's.
    let caller = Caller {
        worktree_path: Some("ssh://box/home/me/app".into()),
        hc_terminal: Some(address),
        ..Default::default()
    };
    let client = HcClient::connect_socket(&scratch.socket).unwrap();
    let mut far = Control::new(client, Paths::new(scratch.dir.path().join("data")), caller);
    assert_eq!(code(far.archive_worktree(true, true).unwrap_err()), "unsupported_on_host");
}

#[test]
fn an_agent_on_a_host_asks_the_app_to_archive_its_worktree() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let mut shell = scratch.control(None);
    let agent = launch(&mut shell, AgentKind::Claude, None);
    let address = shell.sessions().unwrap()[0].address.clone();
    let on = |machine: &str| {
        let caller = Caller {
            agent_id: Some(agent.clone()),
            worktree_path: Some("ssh://buildbox/srv/app".into()),
            cwd: "/srv/app".into(),
            hc_terminal: Some(address.clone()),
            host: Some(HostContext { machine: machine.into(), folder: "/srv/app".into() }),
        };
        let client = HcClient::connect_socket(&scratch.socket).unwrap();
        let data = Paths::new(scratch.dir.path().join("data"));
        let mut far = Control::new(client, data, caller);
        far.poll = Duration::from_millis(15);
        far
    };
    let mut far = on("buildbox");
    // The app asks the host's git over the line.
    assert_eq!(far.app_wait, tempest_core::archive_request::HOST_ANSWER_WAIT);

    far.app_wait = Duration::from_millis(50);
    let unheard = far.archive_worktree(false, false).unwrap_err();
    assert_eq!(unheard.code, "app_not_answering");
    assert!(unheard.message.contains("connected to buildbox"), "{}", unheard.message);
    // A machine can go by a name that is a token.
    let token = "ghp_0123456789abcdef0123456789abcdef0123";
    let mut named_so = on(token);
    named_so.app_wait = Duration::from_millis(50);
    let unheard = named_so.archive_worktree(false, false).unwrap_err();
    assert_eq!(unheard.code, "app_not_answering");
    assert!(!unheard.message.contains(token), "{}", unheard.message);
    let labels = scratch.client.get(&address).unwrap().labels;
    assert!(!labels.contains_key(tempest_hc::labels::ARCHIVE), "the request is taken back");

    far.app_wait = Duration::from_secs(30);
    let app = stand_in_app(&scratch, &address, vec![ArchiveVerdict::Archiving]);
    assert!(far.archive_worktree(false, false).unwrap().archiving);
    assert_eq!(app.join().unwrap().len(), 1);
}

#[test]
fn run_list_and_show_cli_redact_legacy_secrets_and_scrub_disk() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let paths = Paths::new(scratch.dir.path().join("data"));
    let legacy = serde_json::json!({
        "runs": [{
            "id": "run-old-1",
            "name": "legacy",
            "repoId": "repo-1",
            "repoPath": scratch.repo(),
            "repoName": "repo",
            "prompt": "do work",
            "baseLabel": "main",
            "baseCommit": "1234567890ab",
            "createdAtMs": 1700000000000_u64,
            "contestants": [
                {
                    "id": "c1",
                    "agent": "claude",
                    "worktreeId": "w1",
                    "worktreeName": "legacy-claude",
                    "worktreePath": "/tmp/legacy-claude",
                    "branchName": "legacy-claude",
                    "agentId": "a1",
                    "prepareError": "Prepare script failed (exit 1):\nhttps://build:demo-pass@forge.test/app.git"
                },
                {
                    "id": "c2",
                    "agent": "codex",
                    "worktreeId": "w2",
                    "worktreeName": "legacy-codex",
                    "worktreePath": "/tmp/legacy-codex",
                    "branchName": "legacy-codex",
                    "launchError": "https://example.com/file?access_token=demo123"
                }
            ]
        }]
    });
    let legacy_bytes = serde_json::to_vec_pretty(&legacy).unwrap();

    let run_cli_cmd = |line: &str| {
        let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        let (mut out, mut err, mut stdin) = (Vec::new(), Vec::new(), &b""[..]);
        let mut io = tempest_control::cli::Io { out: &mut out, err: &mut err, stdin: &mut stdin };
        let mut connect = || Ok(scratch.control(None));
        let code = tempest_control::cli::run(&args, &mut io, &mut connect);
        (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    };

    // `tempest run list --json` redacts and scrubs disk.
    std::fs::write(paths.fan_out_runs_file(), &legacy_bytes).unwrap();
    let (exit, out, err) = run_cli_cmd("run list --json");
    assert_eq!(exit, 0, "{err}");
    assert!(!out.contains("demo-pass") && !out.contains("demo123"), "{out}");
    let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        parsed["runs"][0]["contestants"][0]["prepareError"],
        "Prepare script failed (exit 1):\nhttps://…@forge.test/app.git"
    );
    assert_eq!(parsed["runs"][0]["contestants"][1]["launchError"], "https://example.com/file?…");
    let disk = std::fs::read_to_string(paths.fan_out_runs_file()).unwrap();
    assert!(!disk.contains("demo-pass") && !disk.contains("demo123"), "{disk}");

    // `tempest run show` (text and `--json`) redacts and scrubs disk.
    std::fs::write(paths.fan_out_runs_file(), &legacy_bytes).unwrap();
    let (exit, text_out, err) = run_cli_cmd("run show run-old-1");
    assert_eq!(exit, 0, "{err}");
    assert!(!text_out.contains("demo-pass") && !text_out.contains("demo123"), "{text_out}");
    assert!(text_out.contains("https://…@forge.test/app.git"), "{text_out}");
    assert!(text_out.contains("https://example.com/file?…"), "{text_out}");
    let disk_after_show = std::fs::read_to_string(paths.fan_out_runs_file()).unwrap();
    assert!(
        !disk_after_show.contains("demo-pass") && !disk_after_show.contains("demo123"),
        "{disk_after_show}"
    );
}
