//! Where `create_worktree` makes a worktree when this Mac is busy, against
//! a scratch herdr-core here and a scratch "far" core standing in for an
//! SSH host (reached through a script, with a home of its own). Skipped
//! when `hc` is not installed.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tempest_control::host_images::HostImageFolder;
use tempest_control::placement::HcRunner;
use tempest_control::placement::host_worktrees::{self, HostRemoval, HostRunner};
use tempest_control::service::{Caller, Control};
use tempest_control::types::{AgentKind, ControlError, CreateWorktreeParams, LaunchAgentParams};
use tempest_core::config::Paths;
use tempest_core::issue::ImageFolder;
use tempest_hc::{HcClient, REQUIRE_HC_ENV, ScratchCore, find_hc_for_test, hc_required, labels};

struct Scratch {
    // Stopped first, however the test ends: the far core (and, before it,
    // the local core whose link reaches it), then the local core.
    _far_core: ScratchCore,
    core: ScratchCore,
    socket: PathBuf,
    client: HcClient,
    dir: tempfile::TempDir,
    far_home: PathBuf,
    _far_state: tempfile::TempDir,
    jj_path: Option<PathBuf>,
}

fn sh_quote_bytes(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    let mut out = Vec::new();
    out.push(b'\'');
    for &byte in path.as_os_str().as_bytes() {
        if byte == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(byte);
        }
    }
    out.push(b'\'');
    out
}

fn isolated_jj_wrapper(dir: &Path, real_jj: &Path) -> PathBuf {
    let real_jj = std::path::absolute(real_jj).unwrap();
    let xdg_dir = dir.join("xdg");
    std::fs::create_dir_all(&xdg_dir).unwrap();
    let mut script = Vec::new();
    script.extend_from_slice(b"#!/bin/sh\nexec env JJ_CONFIG=/dev/null XDG_CONFIG_HOME=");
    script.extend_from_slice(&sh_quote_bytes(&xdg_dir));
    script.extend_from_slice(b" JJ_USER=t JJ_EMAIL=t@example.com ");
    script.extend_from_slice(&sh_quote_bytes(&real_jj));
    script.extend_from_slice(b" \"$@\"\n");
    let wrapper = dir.join("jj-isolated");
    std::fs::write(&wrapper, script).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    wrapper
}

fn git(dir: &Path, args: &[&str]) {
    let done = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(done.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&done.stderr));
}

impl Scratch {
    fn start() -> Option<Scratch> {
        Scratch::start_on(|_| {})
    }

    /// [`Self::start`], with the repository here changed by `set_up` first.
    fn start_on(set_up: impl FnOnce(&Path)) -> Option<Scratch> {
        let hc = find_hc_for_test()?;
        Some(Scratch::start_with_hc(hc, None, |repo, _| set_up(repo)))
    }

    /// [`Self::start`], with an isolated `jj` (empty `JJ_CONFIG`) configured
    /// for both `set_up` and `Control`. Checks `hc` before `jj` so
    /// [`REQUIRE_HC_ENV`] always reaches both guards; returns `None` (after
    /// printing why) only when `hc` is not required.
    fn start_on_jj(set_up: impl FnOnce(&Path, &Path)) -> Option<Scratch> {
        let Some(hc) = find_hc_for_test() else {
            eprintln!("skipped: hc is not installed");
            return None;
        };
        let real_jj = find_jj_for_hc_test()?;
        Some(Scratch::start_with_hc(hc, Some(&real_jj), |repo, jj| {
            set_up(repo, jj.expect("isolated jj wrapper"))
        }))
    }

    fn start_with_hc(
        hc: PathBuf,
        real_jj: Option<&Path>,
        set_up: impl FnOnce(&Path, Option<&Path>),
    ) -> Scratch {
        let dir = tempfile::Builder::new().prefix("tp").tempdir_in("/tmp").unwrap();
        let session = format!("tp-{}", std::process::id());
        let core = ScratchCore::start(&hc, &session, dir.path()).unwrap();
        let socket = core.socket();
        let client = core.connect().unwrap();

        // The far side: its own core, and its own home with a stand-in
        // `claude` on the login shell's PATH that writes down where it ran
        // and with what.
        let far_state = tempfile::Builder::new().prefix("tpf").tempdir_in("/tmp").unwrap();
        let far_home = far_state.path().join("home").canonicalize().unwrap_or_else(|_| {
            std::fs::create_dir_all(far_state.path().join("home")).unwrap();
            far_state.path().join("home").canonicalize().unwrap()
        });
        let bin = far_home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(
            bin.join("claude"),
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > .claude-args.tmp && mv .claude-args.tmp .claude-args\nsleep 30\n",
        )
        .unwrap();
        std::fs::set_permissions(bin.join("claude"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        std::fs::write(
            far_home.join(".profile"),
            format!("PATH={}:$PATH; export PATH\n", bin.display()),
        )
        .unwrap();
        let far_session = format!("tpf-{}", std::process::id());
        let far_core = ScratchCore::watch_far(&hc, &far_session, far_state.path(), &core);
        let script = far_state.path().join("link.sh");
        std::fs::write(
            &script,
            format!(
                "unset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\nPATH={}:$PATH HOME={} SHELL=/bin/sh XDG_STATE_HOME={} HC_SOCKET={} exec sh -c \"$1\"\n",
                bin.display(),
                far_home.display(),
                far_state.path().display(),
                tempest_hc::scratch_socket(far_state.path(), &far_session).display(),
            ),
        )
        .unwrap();
        client
            .add_machine_via(&format!("sh {}", script.display()), "box", Some(&far_session))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !client.machines().unwrap().iter().any(|m| m.name == "box" && m.is_connected()) {
            assert!(Instant::now() < deadline, "the far core never connected");
            std::thread::sleep(Duration::from_millis(50));
        }

        // A repository here, its remote, and a clone of it kept on the host.
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("notes.txt"), "hello\n").unwrap();
        git(&repo, &["add", "notes.txt"]);
        git(&repo, &["commit", "-q", "-m", "first"]);
        let bare = dir.path().join("remote.git");
        git(&repo, &["clone", "-q", "--bare", ".", &bare.display().to_string()]);
        git(&repo, &["remote", "add", "origin", &bare.display().to_string()]);
        let clone = far_home.join("repos").join("app");
        std::fs::create_dir_all(clone.parent().unwrap()).unwrap();
        git(
            dir.path(),
            &["clone", "-q", &bare.display().to_string(), &clone.display().to_string()],
        );

        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
        let jj_path = real_jj.map(|bin| isolated_jj_wrapper(&data, bin));
        let scratch = Scratch {
            _far_core: far_core,
            core,
            socket,
            client,
            dir,
            far_home,
            _far_state: far_state,
            jj_path: jj_path.clone(),
        };
        let repo_path = scratch.repo();
        // Agents started on this side are a stand-in too, never an installed
        // one. (A host's are found on its own PATH.)
        let agent_here = scratch.dir.path().join("agent-here");
        std::fs::write(&agent_here, "#!/bin/sh\ntouch .agent-here\nsleep 30\n").unwrap();
        std::fs::set_permissions(&agent_here, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Only agents decide here: no load average is over 64 per core.
        let mut config = serde_json::json!({
            "worktreeRoot": scratch.dir.path().join("worktrees"),
            "placement": { "maxLoadPerCore": 64.0, "maxWorkingAgents": 1 },
            "claudePath": agent_here,
        });
        if let Some(jj_path) = &jj_path {
            config["jjPath"] = serde_json::json!(jj_path);
        }
        std::fs::write(data.join("config.json"), config.to_string()).unwrap();
        std::fs::write(
            data.join("hosts.json"),
            serde_json::json!({
                "folders": [],
                "repos": [{
                    "machine": "box",
                    "path": clone.display().to_string(),
                    "name": "app",
                    "localRepo": repo_path,
                }],
                "hostSettings": {
                    "box": {
                        "takesWork": true,
                        "placement": { "maxLoadPerCore": 64.0, "maxWorkingAgents": 1 },
                    },
                },
            })
            .to_string(),
        )
        .unwrap();
        set_up(&repo, jj_path.as_deref());
        scratch.control().manager().add_repo(&repo_path).unwrap();
        scratch
    }

    fn jj(&self, args: &[&str]) {
        let bin = self.jj_path.as_deref().unwrap_or_else(|| Path::new("jj"));
        jj_with(bin, Path::new(&self.repo()), args);
    }

    fn repo(&self) -> String {
        self.dir.path().join("repo").canonicalize().unwrap().to_string_lossy().into_owned()
    }

    fn control(&self) -> Control {
        self.control_through(HcClient::connect_socket(&self.socket).unwrap())
    }

    fn control_through(&self, client: HcClient) -> Control {
        let caller = Caller {
            agent_id: None,
            worktree_path: None,
            cwd: self.repo(),
            hc_terminal: None,
            host: None,
        };
        Control::new(client, Paths::new(self.dir.path().join("data")), caller)
    }

    /// Something is already working on this Mac, as far as placement
    /// knows: one agent starting, its limit.
    fn busy_here(&self) {
        let now =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()
                as u64;
        std::fs::write(
            self.dir.path().join("data").join("placement-reservations.json"),
            serde_json::json!({ "entries": [{ "id": "already", "atMs": now }] }).to_string(),
        )
        .unwrap();
    }
}

fn eventually(what: &str, check: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting: {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_busy_mac_sends_new_worktrees_to_a_host_until_it_too_is_full() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let worktree =
        |name: &str, place: Option<&str>, agent: Option<AgentKind>| CreateWorktreeParams {
            name: name.to_owned(),
            place: place.map(str::to_owned),
            agent,
            prompt: agent.map(|_| "go".to_owned()),
            model: agent.map(|_| "opus".to_owned()),
            ..Default::default()
        };

    // 1. Not busy: here.
    let here = scratch.control().create_worktree(worktree("one", None, None)).unwrap();
    assert_eq!(here.machine, None);
    assert!(!here.worktree.path.starts_with("ssh://"));
    // That worktree counts as one agent starting here: this Mac is now at
    // its limit of one.

    // 2. Busy: the host that takes work and keeps a clone gets it, and
    //    the agent asked for starts there.
    let there =
        scratch.control().create_worktree(worktree("two", None, Some(AgentKind::Claude))).unwrap();
    assert_eq!(there.machine.as_deref(), Some("box"));
    let far_path = scratch.far_home.join("tempest/worktrees/repos-app/two");
    assert_eq!(there.worktree.path, format!("ssh://box{}", far_path.display()));
    assert!(there.placement.as_deref().unwrap().starts_with("This Mac is busy (1 agent"));
    assert!(far_path.join("notes.txt").exists());
    let agent = there.agent.expect("an agent was started");
    assert_eq!(agent.worktree_path, there.worktree.path);
    eventually("the agent runs on the host, in the worktree, with its model", || {
        std::fs::read_to_string(far_path.join(".claude-args"))
            .is_ok_and(|args| args.contains("--model\nopus") && args.contains("go"))
    });
    let ours = std::collections::BTreeMap::from([(labels::TERMINAL.to_owned(), agent.id.clone())]);
    let terminal = scratch.client.list(&ours).unwrap().pop().expect("the terminal is listed");
    assert!(terminal.address.starts_with("box/"), "{}", terminal.address);
    assert_eq!(terminal.labels.get(labels::WORKTREE), Some(&there.worktree.path));
    assert_eq!(terminal.labels.get(labels::HOOKS).map(String::as_str), Some("0"));

    // 3. The host's agent counts there now: it is at its limit of one too,
    //    so the next stays here and says why.
    let stuck = scratch.control().create_worktree(worktree("three", None, None)).unwrap();
    assert_eq!(stuck.machine, None);
    assert!(stuck.placement.as_deref().unwrap().contains("no SSH host"), "{:?}", stuck.placement);

    // 4. Asked for by name, whatever the load; and refused where it
    //    cannot go.
    let named = scratch.control().create_worktree(worktree("four", Some("box"), None)).unwrap();
    assert_eq!(named.machine.as_deref(), Some("box"));
    assert!(scratch.far_home.join("tempest/worktrees/repos-app/four").exists());
    let refused =
        scratch.control().create_worktree(worktree("five", Some("nowhere"), None)).unwrap_err();
    assert_eq!(refused.code, "host_not_found");
    let here_anyway =
        scratch.control().create_worktree(worktree("six", Some("here"), None)).unwrap();
    assert_eq!(here_anyway.machine, None);
}

/// A host that has room but whose load cannot be read is not said to have
/// none.
#[test]
fn a_busy_mac_says_which_hosts_load_it_could_not_read() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let uptime = scratch.far_home.join("bin/uptime");
    std::fs::write(&uptime, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&uptime, std::fs::Permissions::from_mode(0o755)).unwrap();
    let worktree = |name: &str| CreateWorktreeParams { name: name.into(), ..Default::default() };

    scratch.busy_here();
    let unread = scratch.control().create_worktree(worktree("one")).unwrap();
    assert_eq!(unread.machine, None);
    let why = unread.placement.unwrap();
    assert!(why.starts_with("This Mac is busy (1 agent starting)"), "{why}");
    assert!(why.contains("known to have room (the load of box could not be read), so"), "{why}");

    // Once it can be read, the host is chosen.
    std::fs::remove_file(&uptime).unwrap();
    let there = scratch.control().create_worktree(worktree("two")).unwrap();
    assert_eq!(there.machine.as_deref(), Some("box"));
}

/// Nor is any host said to have none when herdr-core does not say which there
/// are.
#[test]
fn a_busy_mac_says_that_the_hosts_could_not_be_listed() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    use tempest_hc::Spoilt;

    let make = |name: &str, socket: &Path| {
        scratch.busy_here();
        let mut control = scratch.control_through(HcClient::connect_socket(socket).unwrap());
        let params = CreateWorktreeParams { name: name.into(), ..Default::default() };
        let made = control.create_worktree(params).unwrap();
        (made.machine, made.placement.unwrap())
    };
    const BOX_UNREAD: Spoilt = Spoilt::Replaced(r#"{"machines":[{"name":"box"}]}"#);
    const NAMELESS: Spoilt = Spoilt::Replaced(r#"{"machines":[{"target":"box"}]}"#);
    const EMPTY_NAME: Spoilt =
        Spoilt::Replaced(r#"{"machines":[{"name":"","target":"box","state":"connected"}]}"#);
    const VPS_UNREAD: Spoilt = Spoilt::Replaced(r#"{"machines":[{"name":"vps"}]}"#);
    const BOX_STATELESS: Spoilt =
        Spoilt::Replaced(r#"{"machines":[{"name":"box","target":"me@box"}]}"#);
    for (name, how, said) in [
        // No answer, and one with no list in it.
        ("lost", Spoilt::Lost, "is known to have room (the hosts could not be listed), so"),
        ("none", Spoilt::Unreadable, "is known to have room (the hosts could not be listed), so"),
        // A list with a host in it that cannot be read, and may be the one.
        ("box", BOX_UNREAD, "is known to have room (not every host could be listed), so"),
        ("nameless", NAMELESS, "is known to have room (not every host could be listed), so"),
        ("empty", EMPTY_NAME, "is known to have room (not every host could be listed), so"),
        // Nor is it known of this one whether it is connected.
        ("stateless", BOX_STATELESS, "is known to have room (not every host could be listed), so"),
        // This one does not take new worktrees.
        ("vps", VPS_UNREAD, "keeps a clone of repo has room, so"),
    ] {
        let spoilt =
            scratch.core.spoiling_answers(move |method| (method == "machine.list").then_some(how));
        let (machine, why) = make(name, &spoilt);
        assert_eq!(machine, None);
        assert!(why.starts_with("This Mac is busy (1 agent starting)"), "{why}");
        assert!(why.contains(said), "{name}: {why}");
    }

    // Once they can be, the host is chosen.
    assert_eq!(make("two", &scratch.socket).0.as_deref(), Some("box"));
}

/// Nor is it kept back that this Mac is busy when herdr-core, having told of the
/// agents that make it so, says nothing more.
#[test]
fn a_busy_mac_is_still_said_to_be_when_herdr_core_stops_answering() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let worktree = |name: &str| CreateWorktreeParams { name: name.into(), ..Default::default() };
    let agent = CreateWorktreeParams {
        agent: Some(AgentKind::Claude),
        prompt: Some("go".into()),
        ..worktree("one")
    };
    assert_eq!(scratch.control().create_worktree(agent).unwrap().machine, None);
    // Only the agent itself counts from here on.
    std::fs::remove_file(scratch.dir.path().join("data/placement-reservations.json")).unwrap();

    let stopped = AtomicBool::new(false);
    let socket = scratch.core.spoiling_answers(move |method| {
        let asks_for_hosts = method == "machine.list";
        let lost = stopped.fetch_or(asks_for_hosts, Ordering::Relaxed) || asks_for_hosts;
        (lost && matches!(method, "machine.list" | "terminal.list"))
            .then_some(tempest_hc::Spoilt::Lost)
    });
    let mut control = scratch.control_through(HcClient::connect_socket(&socket).unwrap());
    let made = control.create_worktree(worktree("two")).unwrap();
    assert_eq!(made.machine, None);
    let why = made.placement.expect("it is said that this Mac is busy");
    assert!(why.starts_with("This Mac is busy (1 agent working)"), "{why}");
    assert!(why.contains("the hosts could not be listed"), "{why}");
}

/// Nor when it says which hosts there are, but then nothing of the agents any
/// more: they count as it told of them before, here and on the hosts.
#[test]
fn a_busy_mac_does_not_seem_free_when_its_agents_are_not_listed_again() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tempest_hc::Spoilt;

    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let worktree = |name: &str| CreateWorktreeParams { name: name.into(), ..Default::default() };
    let with_agent = |name: &str| CreateWorktreeParams {
        agent: Some(AgentKind::Claude),
        prompt: Some("go".into()),
        ..worktree(name)
    };
    // Only the agents that are open count: what was placed before does not.
    let forget_placed = || {
        std::fs::remove_file(scratch.dir.path().join("data/placement-reservations.json")).unwrap();
    };
    // The first listing of the agents after one of the hosts is spoilt.
    let make = |params: CreateWorktreeParams, hosts: Option<Spoilt>, agents: Spoilt| {
        let hosts_listed = AtomicBool::new(false);
        let socket = scratch.core.spoiling_answers(move |method| match method {
            "machine.list" => {
                hosts_listed.store(true, Ordering::Relaxed);
                hosts
            }
            "terminal.list" => hosts_listed.swap(false, Ordering::Relaxed).then_some(agents),
            _ => None,
        });
        let mut control = scratch.control_through(HcClient::connect_socket(&socket).unwrap());
        let made = control.create_worktree(params).unwrap();
        forget_placed();
        (made.machine, made.placement.unwrap_or_default())
    };
    assert_eq!(scratch.control().create_worktree(with_agent("one")).unwrap().machine, None);
    forget_placed();

    // What is wrong with the list of hosts is still said.
    let nameless = Spoilt::Replaced(r#"{"machines":[{"target":"box"}]}"#);
    let not_listed =
        [("two", Spoilt::Refused), ("three", Spoilt::Lost), ("four", Spoilt::Unreadable)];
    for (name, agents) in not_listed {
        let (machine, why) = make(worktree(name), Some(nameless), agents);
        assert_eq!(machine, None);
        assert!(why.starts_with("This Mac is busy (1 agent working)"), "{name}: {why}");
        assert!(why.contains("(not every host could be listed), so"), "{name}: {why}");
    }
    // Or that the host could not be asked either, once the connection is lost.
    let (machine, why) = make(worktree("five"), None, Spoilt::Lost);
    assert_eq!(machine, None);
    assert!(why.starts_with("This Mac is busy (1 agent working)"), "{why}");
    assert!(why.contains("(the load of box could not be read), so"), "{why}");

    // A host that can be asked is chosen, until its own agent fills it.
    let (machine, why) = make(with_agent("six"), None, Spoilt::Unreadable);
    assert_eq!(machine.as_deref(), Some("box"), "{why}");
    for (name, agents) in [("seven", Spoilt::Refused), ("eight", Spoilt::Unreadable)] {
        let (machine, why) = make(worktree(name), None, agents);
        assert_eq!(machine, None);
        assert!(why.starts_with("This Mac is busy (1 agent working)"), "{name}: {why}");
        assert!(why.contains("keeps a clone of repo has room, so"), "{name}: {why}");
    }
}

fn jj_with(bin: &Path, dir: &Path, args: &[&str]) {
    let done = std::process::Command::new(bin).args(args).current_dir(dir).output().unwrap();
    if !done.status.success() {
        panic!(
            "{}: {}",
            tempest_core::redact::without_secrets_in_command("jj", args),
            tempest_core::redact::without_secrets_in_plain_output(&String::from_utf8_lossy(
                &done.stderr
            ))
        );
    }
}

fn find_jj_for_hc_test() -> Option<PathBuf> {
    find_jj_for_hc_test_in(&tempest_core::config::PathResolver::default(), hc_required())
}

fn find_jj_for_hc_test_in(
    resolver: &tempest_core::config::PathResolver,
    required: bool,
) -> Option<PathBuf> {
    match resolver.resolve("jj", None) {
        Ok(path) => Some(path),
        Err(_) if required => panic!(
            "{REQUIRE_HC_ENV} is set, but `jj` was not found on PATH ({:?}); \
             refusing to skip hc-dependent placement test",
            tempest_core::redact::without_secrets_in_plain_output(resolver.search_path())
        ),
        Err(_) => {
            eprintln!("skipped: jj is not installed");
            None
        }
    }
}

#[test]
fn find_jj_for_hc_test_skips_unless_required() {
    let empty = tempfile::tempdir().unwrap();
    let empty_resolver =
        tempest_core::config::PathResolver::with_search_path(empty.path().to_str().unwrap());
    assert_eq!(find_jj_for_hc_test_in(&empty_resolver, false), None);
    assert!(
        std::panic::catch_unwind(|| find_jj_for_hc_test_in(&empty_resolver, true)).is_err(),
        "missing jj must fail hc-dependent placement tests when TEMPEST_REQUIRE_HC is set"
    );

    let secret_dir = empty.path().join("build-ghp_0123456789abcdefghijklmnopqrstuvwxyz/bin");
    let secret_resolver =
        tempest_core::config::PathResolver::with_search_path(secret_dir.to_str().unwrap());
    let panic =
        std::panic::catch_unwind(|| find_jj_for_hc_test_in(&secret_resolver, true)).unwrap_err();
    let panic_msg = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or_default();
    assert!(
        !panic_msg.contains("ghp_0123456789abcdefghijklmnopqrstuvwxyz"),
        "missing-jj panic leaked credential from PATH: {panic_msg}"
    );

    let nonexec = tempfile::tempdir().unwrap();
    let nonexec_jj = nonexec.path().join("jj");
    std::fs::write(&nonexec_jj, "#!/bin/sh\necho 'jj 0.40.0'\n").unwrap();
    std::fs::set_permissions(&nonexec_jj, std::fs::Permissions::from_mode(0o644)).unwrap();
    let nonexec_resolver =
        tempest_core::config::PathResolver::with_search_path(nonexec.path().to_str().unwrap());
    assert_eq!(find_jj_for_hc_test_in(&nonexec_resolver, false), None);
    assert!(std::panic::catch_unwind(|| find_jj_for_hc_test_in(&nonexec_resolver, true)).is_err());

    let present = tempfile::tempdir().unwrap();
    let present_jj = present.path().join("jj");
    std::fs::write(&present_jj, "#!/bin/sh\necho 'jj 0.40.0'\n").unwrap();
    std::fs::set_permissions(&present_jj, std::fs::Permissions::from_mode(0o755)).unwrap();
    let present_resolver =
        tempest_core::config::PathResolver::with_search_path(present.path().to_str().unwrap());
    assert_eq!(find_jj_for_hc_test_in(&present_resolver, false), Some(present_jj.clone()));
    assert_eq!(find_jj_for_hc_test_in(&present_resolver, true), Some(present_jj));
}

/// A Jujutsu repository with a `.git` folder: a jj workspace here, a Git
/// worktree on a host.
#[test]
fn a_colocated_jujutsu_repository_goes_to_a_host_as_a_git_one() {
    let Some(scratch) = Scratch::start_on_jj(|repo, jj| {
        git(repo, &["fetch", "-q", "origin"]);
        git(repo, &["branch", "mine", "main"]);
        jj_with(jj, repo, &["--quiet", "git", "init", "--colocate", "."]);
    }) else {
        return;
    };
    let worktree = |name: &str| CreateWorktreeParams { name: name.into(), ..Default::default() };
    // 1. This Mac has room.
    let here = scratch.control().create_worktree(worktree("one")).unwrap();
    assert_eq!(here.machine, None);
    assert!(Path::new(&here.worktree.path).join(".jj").exists());

    // 2. It has none left, but no host has a bookmark that was not pushed.
    let unpushed = |name: &str, place: Option<&str>| CreateWorktreeParams {
        branch: Some("mine".into()),
        use_existing_branch: true,
        place: place.map(str::to_owned),
        ..worktree(name)
    };
    let mine = scratch.control().create_worktree(unpushed("mine", None)).unwrap();
    assert_eq!(mine.machine, None);
    let refused = scratch.control().create_worktree(unpushed("far", Some("box"))).unwrap_err();
    assert!(refused.message.contains("Push it first"), "{}", refused.message);

    // The bookmark given is where it starts, though the
    //    clone there has that branch out.
    let there = scratch
        .control()
        .create_worktree(CreateWorktreeParams {
            branch: Some("main".into()),
            use_existing_branch: true,
            agent: Some(AgentKind::Claude),
            prompt: Some("go".into()),
            ..worktree("two")
        })
        .unwrap();
    assert_eq!(there.machine.as_deref(), Some("box"));
    let far = scratch.far_home.join("tempest/worktrees/repos-app/two");
    assert_eq!(there.worktree.path, format!("ssh://box{}", far.display()));
    assert!(far.join(".git").is_file() && !far.join(".jj").exists());
    assert!(there.warnings.iter().any(|said| said.contains("not pushed")), "{:?}", there.warnings);
    assert!(there.warnings.iter().any(|said| said.contains("use git")), "{:?}", there.warnings);
    eventually("the agent there is told to use git", || {
        std::fs::read_to_string(far.join(".claude-args"))
            .is_ok_and(|args| args.contains("go") && args.contains("not a Jujutsu one"))
    });

    // One started there later is told as well, though only this made the
    // worktree and the app has not written it down.
    std::fs::remove_file(far.join(".claude-args")).unwrap();
    let later = tempest_control::types::LaunchAgentParams {
        agent: Some(AgentKind::Claude),
        prompt: Some("again".into()),
        worktree: Some(there.worktree.path.clone()),
        ..Default::default()
    };
    scratch.control().launch(later).unwrap();
    eventually("the second agent is told to use git", || {
        std::fs::read_to_string(far.join(".claude-args"))
            .is_ok_and(|args| args.contains("again") && args.contains("not a Jujutsu one"))
    });

    // 3. A commit that was not pushed is no base for a run there, whatever
    //    room the host has.
    let hosts_file = scratch.dir.path().join("data").join("hosts.json");
    let mut hosts: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&hosts_file).unwrap()).unwrap();
    hosts["hostSettings"]["box"]["placement"]["maxWorkingAgents"] = 9.into();
    std::fs::write(&hosts_file, hosts.to_string()).unwrap();
    scratch.busy_here();
    scratch.jj(&["commit", "-m", "local"]);
    let run = |place: Option<&str>| tempest_control::types::FanOutParams {
        prompt: "Fix it".into(),
        contestants: vec![
            tempest_core::fan_out::ContestantSpec::new(AgentKind::Claude, None, None),
            tempest_core::fan_out::ContestantSpec::new(
                AgentKind::Claude,
                Some("opus".into()),
                None,
            ),
        ],
        base: tempest_core::vcs::BaseSpec::CurrentHead,
        name: Some("race".into()),
        repo: None,
        from_agent_id: None,
        no_header: true,
        place: place.map(str::to_owned),
    };
    let refused = scratch.control().fan_out(run(Some("box"))).unwrap_err();
    assert_eq!(refused.code, "host_repo_missing");
    let stayed = scratch.control().fan_out(run(None)).unwrap();
    assert_eq!(stayed.contestants.len(), 2);
    for contestant in &stayed.contestants {
        assert!(!contestant.worktree_path.starts_with("ssh://"), "{}", contestant.worktree_path);
    }
    // One that was pushed is.
    let pushed = tempest_control::types::FanOutParams {
        base: tempest_core::vcs::BaseSpec::Ref("main".into()),
        ..run(None)
    };
    let went = scratch.control().fan_out(pushed).unwrap();
    for contestant in &went.contestants {
        assert!(contestant.worktree_path.starts_with("ssh://box"), "{}", contestant.worktree_path);
    }
}

/// One without a `.git` folder has nothing a host could clone.
#[test]
fn a_jujutsu_repository_without_a_git_folder_stays_here() {
    let Some(scratch) = Scratch::start_on_jj(|repo, jj| {
        std::fs::remove_dir_all(repo.join(".git")).unwrap();
        jj_with(jj, repo, &["--quiet", "git", "init", "--no-colocate", "."]);
    }) else {
        return;
    };
    scratch.busy_here();
    let worktree = |name: &str, place: Option<&str>| CreateWorktreeParams {
        name: name.into(),
        place: place.map(str::to_owned),
        ..Default::default()
    };
    let here = scratch.control().create_worktree(worktree("one", None)).unwrap();
    assert_eq!(here.machine, None);
    let refused = scratch.control().create_worktree(worktree("two", Some("box"))).unwrap_err();
    assert!(refused.message.contains("needs a .git folder"), "{}", refused.message);
}

/// Another project may have been put at the path of the clone a host keeps: a
/// busy Mac makes nothing in it, and who names the host still can.
#[test]
fn a_busy_mac_makes_no_worktree_in_a_clone_that_has_another_remote_now() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let hosts = scratch.dir.path().join("data/hosts.json");
    let mut saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&hosts).unwrap()).unwrap();
    let had = tempest_core::host_worktrees::RemoteId::of("git@example.test:team/app.git");
    saved["repos"][0]["remoteId"] = serde_json::json!(had);
    std::fs::write(&hosts, saved.to_string()).unwrap();
    let make = |place: Option<&str>| {
        scratch.busy_here();
        scratch.control().create_worktree(CreateWorktreeParams {
            name: "one".to_owned(),
            place: place.map(str::to_owned),
            ..Default::default()
        })
    };
    let refused = make(None).unwrap_err();
    assert!(refused.message.contains("another remote than it had"), "{}", refused.message);
    assert!(!scratch.far_home.join("tempest/worktrees/repos-app/one").exists());
    assert_eq!(make(Some("box")).unwrap().machine.as_deref(), Some("box"));
}

/// What Repository Settings say of the hosts narrows what is chosen, for
/// `create_worktree` and fan-out runs alike, and not what is asked for by name.
#[test]
fn a_repository_says_which_hosts_are_chosen_for_it() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let allow = |hosts: serde_json::Value| {
        let settings = serde_json::json!({ scratch.repo(): { "automaticHosts": hosts } });
        let file = scratch.dir.path().join("data").join("repo-settings.json");
        std::fs::write(file, settings.to_string()).unwrap();
    };
    let make = |name: &str, place: Option<&str>| {
        let params = CreateWorktreeParams {
            name: name.to_owned(),
            place: place.map(str::to_owned),
            ..Default::default()
        };
        let made = scratch.control().create_worktree(params).unwrap();
        (made.machine, made.placement.unwrap_or_default())
    };
    let fan_out = |name: &str| {
        let contestant = |model: &str| {
            tempest_core::fan_out::ContestantSpec::new(AgentKind::Claude, Some(model.into()), None)
        };
        let run = scratch.control().fan_out(tempest_control::types::FanOutParams {
            prompt: "Fix it".into(),
            contestants: vec![contestant("opus"), contestant("sonnet")],
            base: tempest_core::vcs::BaseSpec::Trunk,
            name: Some(name.into()),
            repo: None,
            from_agent_id: None,
            no_header: true,
            place: None,
        });
        let paths = run.unwrap().contestants.into_iter().map(|made| made.worktree_path);
        let on_box = |path: String| {
            let there = path.starts_with("ssh://box/");
            if !there {
                eventually("the stand-in runs here", || {
                    Path::new(&path).join(".agent-here").exists()
                });
            }
            there
        };
        paths.map(on_box).collect::<Vec<_>>()
    };
    // This Mac is full, and `box`, which takes work, has room for all of it.
    let hosts_file = scratch.dir.path().join("data").join("hosts.json");
    let mut hosts: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&hosts_file).unwrap()).unwrap();
    hosts["hostSettings"]["box"]["placement"]["maxWorkingAgents"] = 9.into();
    std::fs::write(&hosts_file, hosts.to_string()).unwrap();
    scratch.busy_here();

    // 1. Kept on this Mac, unless a host is asked for by name.
    allow(serde_json::json!({ "mode": "thisMac" }));
    let (machine, why) = make("one", None);
    assert_eq!(machine, None);
    assert!(why.contains("the settings of repo keep its work on this Mac"), "{why}");
    assert_eq!(fan_out("kept"), [false, false]);
    let (machine, why) = make("two", Some("box"));
    assert_eq!(machine.as_deref(), Some("box"));
    assert!(why.contains("as asked, though the settings of repo keep"), "{why}");

    // 2. Only a host that is gone is selected: `box` is not used for it.
    allow(serde_json::json!({ "mode": "selected", "hosts": ["gone"] }));
    let (machine, why) = make("three", None);
    assert_eq!(machine, None);
    assert!(why.contains("no SSH host that the settings of repo allow"), "{why}");
    assert_eq!(fan_out("lost"), [false, false]);

    // 3. Selected, it is.
    allow(serde_json::json!({ "mode": "selected", "hosts": ["gone", "box"] }));
    let (machine, why) = make("four", None);
    assert_eq!(machine.as_deref(), Some("box"));
    assert!(why.starts_with("This Mac is busy (") && why.ends_with("made on box."), "{why}");
    assert_eq!(fan_out("sent"), [true, true]);
    let (_, why) = make("five", Some("box"));
    assert_eq!(why, "It was made on box, as asked.");
}

/// The host stops answering for its repository just as a worktree is there: it
/// is made all the same, and whoever asked for it is told.
#[test]
fn a_worktree_its_host_cannot_list_is_made_with_a_warning() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let make = |name: &str| {
        let params = CreateWorktreeParams {
            name: name.to_owned(),
            place: Some("box".to_owned()),
            ..Default::default()
        };
        scratch.control().create_worktree(params).unwrap()
    };
    let unlisted = "could not list its worktrees";
    let fine = make("one");
    assert!(!fine.warnings.iter().any(|said| said.contains(unlisted)), "{:?}", fine.warnings);

    // The last thing git does for a new worktree there is to run this, after
    // which it can no longer read the clone's settings.
    let hook = scratch.far_home.join("repos/app/.git/hooks/post-checkout");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(
        &hook,
        "#!/bin/sh\necho '[broken' >> \"$(git rev-parse --git-common-dir)/config\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let made = make("two");
    let folder = scratch.far_home.join("tempest/worktrees/repos-app/two");
    assert_eq!(made.worktree.path, format!("ssh://box{}", folder.display()));
    assert!(folder.join("notes.txt").exists());
    let told: Vec<&String> = made.warnings.iter().filter(|said| said.contains(unlisted)).collect();
    assert_eq!(told.len(), 1, "{:?}", made.warnings);
    assert!(
        told[0].starts_with("It was made, but box could not list") && told[0].contains("config")
    );
    let shown = tempest_control::format::created_worktree(&made);
    assert!(shown.contains(&format!("  warning: {}", told[0])), "{shown}");
}

/// What herdr-core says when it could not run a program there names the folder,
/// which can have an address in it.
#[test]
fn a_host_that_cannot_run_a_program_does_not_show_a_sign_in() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let runner = HcRunner { client: scratch.client.clone(), machine: "box".to_owned() };
    let folder = Some("/srv/https://me:s3cret@a.test/x");
    let error = runner.run(&["git", "status"], folder, host_worktrees::QUICK).unwrap_err();
    assert!(error.starts_with("box: ") && error.contains("a.test/x"), "{error}");
    assert!(!error.contains("s3cret"), "{error}");
}

#[test]
fn a_submodules_stash_is_found_on_a_host_and_keeps_its_worktree() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let runner = HcRunner { client: scratch.client.clone(), machine: "box".to_owned() };
    let repo = scratch.far_home.join("repos/app");
    let (repo, at) = (repo.display().to_string(), scratch.far_home.join("task"));
    git(Path::new(&repo), &["worktree", "add", "-q", &at.display().to_string()]);
    let remote = scratch.dir.path().join("remote.git").display().to_string();
    let add = ["-c", "protocol.file.allow=always", "submodule", "--quiet", "add", &remote, "lib"];
    git(&at, &add);
    let there = at.display().to_string();
    let found = || host_worktrees::has_commits_only_in_submodules(&runner, &there);
    assert_eq!(found(), Ok(false));

    std::fs::write(at.join("lib/notes.txt"), "stashed\n").unwrap();
    git(&at.join("lib"), &["stash", "-q"]);
    assert_eq!(found(), Ok(true));
    let remove = |removal| host_worktrees::remove_worktree(&runner, &repo, &there, removal, None);
    let kept = remove(HostRemoval::WithChanges).unwrap_err();
    assert!(kept.contains("has commits or stashes") && at.join("lib/.git").exists(), "{kept}");
    assert_eq!(remove(HostRemoval::Forced), Ok(None));
    assert!(!at.exists());
}

/// The host is lost once the worktree is there, before the agent is started:
/// the worktree is told of, with what went wrong beside it.
#[test]
fn a_worktree_whose_host_is_lost_before_its_agent_starts_is_told_of() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    // The prepare script is the last thing run there before the agent. This one
    // takes the link away, so that nothing reconnects, and stops the far core.
    let far_state = scratch.far_home.parent().unwrap();
    let hc = find_hc_for_test().unwrap();
    let session = format!("tpf-{}", std::process::id());
    let quoted = |path: &Path| tempest_core::agents::shell_quote(&path.to_string_lossy());
    let cut = format!(
        "mv {} {}; XDG_STATE_HOME={} HC_SOCKET={} HC_SESSION={session} {} server stop",
        quoted(&far_state.join("link.sh")),
        quoted(&far_state.join("link.off")),
        quoted(far_state),
        quoted(&tempest_hc::scratch_socket(far_state, &session)),
        quoted(&hc),
    );
    let settings = tempest_core::config::RepoSettings { prepare_script: cut, ..Default::default() };
    scratch.control().manager().save_repo_settings(&scratch.repo(), &settings).unwrap();

    let params = CreateWorktreeParams {
        name: "one".to_owned(),
        place: Some("box".to_owned()),
        agent: Some(AgentKind::Claude),
        prompt: Some("go".to_owned()),
        ..Default::default()
    };
    let made = scratch.control().create_worktree(params).unwrap();
    let folder = scratch.far_home.join("tempest/worktrees/repos-app/one");
    assert!(folder.join("notes.txt").exists());
    assert_eq!(made.worktree.path, format!("ssh://box{}", folder.display()));
    assert_eq!(made.machine.as_deref(), Some("box"));
    assert!(made.agent.is_none());
    let reason = made.launch_error.as_deref().expect("why there is no agent");
    assert!(reason.contains("box"), "{reason}");
    assert!(!made.agent_may_be_running, "{reason}");
    assert!(!folder.join(".claude-args").exists());
}

#[test]
fn an_image_larger_than_one_message_is_saved_whole_on_a_host() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let worktree = scratch.far_home.join("a worktree");
    std::fs::create_dir_all(&worktree).unwrap();
    let place = HostImageFolder {
        client: &scratch.client,
        machine: "box",
        worktree: worktree.to_str().unwrap(),
    };
    let folder = place.make().unwrap();
    assert_eq!(folder, worktree.join(".tempest/issue-images"));
    let image: Vec<u8> = (0..9_000_000u32).map(|n| (n % 251) as u8).collect();
    place.write(&folder.join("image-1.png"), &image).unwrap();
    assert!(std::fs::read(folder.join("image-1.png")).unwrap() == image);
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&folder.join("image-1.png")), 0o600);

    // One that cannot be finished leaves nothing under its name or another.
    std::fs::create_dir(folder.join("image-2.png")).unwrap();
    std::fs::set_permissions(folder.join("image-2.png"), PermissionsExt::from_mode(0o500)).unwrap();
    place.write(&folder.join("image-2.png"), &image[..8]).unwrap_err();
    let mut left: Vec<String> = std::fs::read_dir(&folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(left, [".gitignore", "image-1.png", "image-2.png"]);
    assert_eq!(std::fs::read_dir(folder.join("image-2.png")).unwrap().count(), 0);
}

/// The far machine is taken for one that runs Windows, with stand-ins for what is
/// used of it: Git's shell, and the PowerShell that says where the agent is.
#[test]
fn a_long_prompt_is_only_left_on_a_windows_host_where_its_agent_starts() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let (git_root, bin) = (scratch.far_home.join("Git"), scratch.far_home.join("bin"));
    std::fs::create_dir_all(git_root.join("bin")).unwrap();
    std::os::unix::fs::symlink("/bin/sh", git_root.join("bin/sh.exe")).unwrap();
    let powershell = bin.join("powershell.exe");
    let says = format!("#!/bin/sh\necho '{}'\n", bin.join("claude").display());
    std::fs::write(&powershell, says).unwrap();
    std::fs::set_permissions(&powershell, PermissionsExt::from_mode(0o755)).unwrap();
    let windows = tempest_hc::windows::WindowsMachine {
        arch: "x86_64".into(),
        home: scratch.far_home.display().to_string(),
        git_root: Some(git_root.display().to_string()),
    };
    scratch.client.remember_windows("box", windows).unwrap();

    let worktree = scratch.far_home.join("a worktree");
    std::fs::create_dir_all(&worktree).unwrap();
    let path = format!("ssh://box{}", worktree.display());
    // The prompts that are saved there now.
    let saved = || -> Vec<String> {
        let Ok(folders) = std::fs::read_dir(worktree.join(".tempest/prompts")) else {
            return Vec::new();
        };
        let prompt = |folder: std::fs::DirEntry| folder.path().join("prompt.md");
        folders.map(|folder| std::fs::read_to_string(prompt(folder.unwrap())).unwrap()).collect()
    };
    // Launches an agent that may be started going by the first of `answers`, then
    // the next. Returns what was saved there each time that was asked.
    let launch = |prompt: &str, answers: &[bool]| {
        let asked = std::cell::RefCell::new(Vec::new());
        let may_start = |asked_of: &str| {
            assert_eq!(asked_of, path);
            let mut asked = asked.borrow_mut();
            asked.push(saved());
            match answers[asked.len() - 1] {
                true => Ok(()),
                false => Err(ControlError::new(409, "not_the_worktree", "another project")),
            }
        };
        let params = LaunchAgentParams {
            agent: Some(AgentKind::Claude),
            prompt: Some(prompt.to_owned()),
            no_header: true,
            ..Default::default()
        };
        let mut control = scratch.control_through(scratch.client.clone());
        let launched = control.launch_in_host_worktree(&path, params, &may_start);
        (launched.map(drop).map_err(|error| error.code), asked.into_inner())
    };
    let refused = || Err("not_the_worktree".to_owned());
    let long = "Fix \"it's\" at $HOME\n".repeat(2_000);
    let nothing = Vec::<String>::new;

    // Another project was put there while the launch was prepared.
    assert_eq!(launch(&long, &[false]), (refused(), vec![nothing()]));
    assert!(!worktree.join(".tempest").exists());
    // Or while the prompt was being saved.
    assert_eq!(launch(&long, &[true, false]), (refused(), vec![nothing(), vec![long.clone()]]));
    assert_eq!(saved(), nothing());
    assert_eq!(std::fs::read_dir(worktree.join(".tempest/prompts")).unwrap().count(), 0);
    let started = || worktree.join(".claude-args").exists();
    assert!(!started());

    // One that fits on the command line is not saved, so that is asked once.
    assert_eq!(launch("Fix it", &[false]), (refused(), vec![nothing()]));
    // Nothing is in the way: the agent is told where to read it.
    assert_eq!(launch(&long, &[true, true]), (Ok(()), vec![nothing(), vec![long.clone()]]));
    eventually("the agent starts there", started);
    let told = std::fs::read_to_string(worktree.join(".claude-args")).unwrap();
    assert!(told.contains("is in the file .tempest/prompts/"), "{told}");
    assert_eq!(saved(), [long]);
}

#[test]
fn back_to_back_worktrees_see_each_other_before_any_agent_reports() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    scratch.busy_here();
    let params = |name: &str| CreateWorktreeParams { name: name.to_owned(), ..Default::default() };
    // The host takes one; the second, made at once, finds it taken.
    let first = scratch.control().create_worktree(params("a")).unwrap();
    assert_eq!(first.machine.as_deref(), Some("box"));
    let second = scratch.control().create_worktree(params("b")).unwrap();
    assert_eq!(second.machine, None, "{:?}", second.placement);
}

/// Both look at this Mac while it has room for one. The one that does not get
/// it goes to the host, as it would have if it had come later.
#[test]
fn two_worktrees_made_at_once_do_not_both_take_the_last_room_here() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    // No reservation can be made until both have measured this Mac. (They wait
    // two seconds for the lock at most.)
    let lock = scratch.dir.path().join("data/.placement-reservations.lock");
    let lock = std::fs::File::create(lock).unwrap();
    lock.lock().unwrap();
    let made = std::thread::scope(|scope| {
        let making = ["a", "b"].map(|name| {
            let scratch = &scratch;
            let params = CreateWorktreeParams { name: name.to_owned(), ..Default::default() };
            scope.spawn(move || scratch.control().create_worktree(params).unwrap())
        });
        std::thread::sleep(Duration::from_secs(1));
        lock.unlock().unwrap();
        making.map(|made| made.join().unwrap())
    });
    let (there, here): (Vec<_>, Vec<_>) = made.iter().partition(|made| made.machine.is_some());
    let notes = made.each_ref().map(|made| &made.placement);
    assert_eq!((here.len(), there.len()), (1, 1), "{notes:?}");
    assert_eq!(here[0].placement, None);
    assert_eq!(there[0].machine.as_deref(), Some("box"));
    let why = there[0].placement.as_deref().unwrap();
    assert!(why.starts_with("This Mac is busy (1 agent starting)"), "{why}");
}

#[test]
fn a_fan_out_run_on_a_busy_mac_puts_its_contestants_on_a_host_at_the_base_commit() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    // The host has room for two; this Mac for none.
    let hosts_file = scratch.dir.path().join("data").join("hosts.json");
    let mut hosts: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&hosts_file).unwrap()).unwrap();
    hosts["hostSettings"]["box"]["placement"]["maxWorkingAgents"] = 2.into();
    std::fs::write(&hosts_file, hosts.to_string()).unwrap();
    scratch.busy_here();

    let run = scratch
        .control()
        .fan_out(tempest_control::types::FanOutParams {
            prompt: "Fix it".into(),
            contestants: vec![
                tempest_core::fan_out::ContestantSpec::new(AgentKind::Claude, None, None),
                tempest_core::fan_out::ContestantSpec::new(
                    AgentKind::Claude,
                    Some("opus".into()),
                    None,
                ),
            ],
            base: tempest_core::vcs::BaseSpec::Trunk,
            name: Some("race".into()),
            repo: None,
            from_agent_id: None,
            no_header: true,
            place: None,
        })
        .unwrap();
    assert_eq!(run.contestants.len(), 2);
    let base = run.base_commit.clone();
    for contestant in &run.contestants {
        let (machine, there) =
            tempest_core::hosts::parse_host_path(&contestant.worktree_path).expect("on a host");
        assert_eq!(machine, "box");
        assert_eq!(contestant.worktree_id, contestant.worktree_path);
        assert!(contestant.worktree_identity.is_none());
        assert!(contestant.launch_error.is_none(), "{:?}", contestant.launch_error);
        let head = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(there)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), base);
        let branch = std::process::Command::new("git")
            .args(["branch", "--show-current"])
            .current_dir(there)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&branch.stdout).trim(), contestant.branch_name);
        let args = Path::new(there).join(".claude-args");
        eventually("the contestant's agent runs there", || args.exists());
    }
    // A third worktree finds the host full: two agents working there.
    let after = scratch
        .control()
        .create_worktree(CreateWorktreeParams { name: "after".into(), ..Default::default() })
        .unwrap();
    assert_eq!(after.machine, None, "{:?}", after.placement);
}

#[test]
fn a_fan_out_run_goes_where_it_is_asked_whatever_the_load() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let fan_out = |name: &str, place: &str| tempest_control::types::FanOutParams {
        prompt: "Fix it".into(),
        contestants: vec![
            tempest_core::fan_out::ContestantSpec::new(AgentKind::Claude, None, None),
            tempest_core::fan_out::ContestantSpec::new(
                AgentKind::Claude,
                Some("opus".into()),
                None,
            ),
        ],
        base: tempest_core::vcs::BaseSpec::Trunk,
        name: Some(name.into()),
        repo: None,
        from_agent_id: None,
        no_header: true,
        place: Some(place.into()),
    };

    // 1. This Mac has room, but the host was named: every contestant goes
    //    there, at the base commit.
    let there = scratch.control().fan_out(fan_out("far", "box")).unwrap();
    assert_eq!(there.contestants.len(), 2);
    for contestant in &there.contestants {
        let (machine, path) =
            tempest_core::hosts::parse_host_path(&contestant.worktree_path).expect("on a host");
        assert_eq!(machine, "box");
        assert!(Path::new(path).starts_with(&scratch.far_home), "{path}");
    }

    // The same run again: the names taken on the host (not on this Mac)
    // are avoided rather than failing halfway.
    let again = scratch.control().fan_out(fan_out("far", "box")).unwrap();
    assert_eq!(again.contestants.len(), 2);
    for (first, second) in there.contestants.iter().zip(&again.contestants) {
        assert_ne!(first.worktree_name, second.worktree_name);
        assert_ne!(first.branch_name, second.branch_name);
        assert!(second.worktree_path.starts_with("ssh://box"), "{}", second.worktree_path);
    }

    // 2. This Mac is busy, but it was asked for: every contestant stays.
    scratch.busy_here();
    let here = scratch.control().fan_out(fan_out("near", "here")).unwrap();
    assert_eq!(here.contestants.len(), 2);
    for contestant in &here.contestants {
        assert!(!contestant.worktree_path.starts_with("ssh://"), "{}", contestant.worktree_path);
        assert!(contestant.worktree_identity.is_some());
    }

    // 3. A host there is no such thing as is refused before anything is made.
    let refused = scratch.control().fan_out(fan_out("lost", "nowhere")).unwrap_err();
    assert_eq!(refused.code, "host_not_found");
    assert_eq!(scratch.control().fan_out_runs(None).unwrap().len(), 3);
}

/// An id saved before capitals counted can be of `team/App` or of `team/app`. The
/// clones are asked, whether the host is chosen or named, and one of the other
/// repository does not keep the right one from being used.
#[test]
fn a_clone_of_a_repository_with_other_capitals_is_passed_over() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let origin = |dir: &Path, url: &str| git(dir, &["remote", "set-url", "origin", url]);
    let repos = scratch.far_home.join("repos");
    git(&repos, &["clone", "-q", "app", "small"]);
    origin(&repos.join("small"), "git@forge.test:team/app.git");
    origin(&repos.join("app"), "git@forge.test:team/App.git");
    origin(Path::new(&scratch.repo()), "git@forge.test:team/App.git");

    let hosts = scratch.dir.path().join("data/hosts.json");
    let mut saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&hosts).unwrap()).unwrap();
    // The digest of `forge.test/team/app`.
    let old = "97c5d42e59b2b7ad9877f24e857ad5577bea339651a0a008892525e7d6078b40";
    let kept = |name: &str| {
        serde_json::json!({
            "machine": "box", "path": repos.join(name), "name": name, "remoteId": old,
        })
    };
    let mut keep = |names: &[&str]| {
        saved["repos"] = names.iter().map(|name| kept(name)).collect();
        saved["hostSettings"]["box"]["placement"]["maxWorkingAgents"] = 9.into();
        std::fs::write(&hosts, saved.to_string()).unwrap();
        scratch.busy_here();
    };
    let make = |name: &str, place: Option<&str>| {
        scratch.control().create_worktree(CreateWorktreeParams {
            name: name.to_owned(),
            place: place.map(str::to_owned),
            ..Default::default()
        })
    };
    keep(&["small", "app"]);
    for (name, place) in [("chosen", None), ("named", Some("box"))] {
        let made = make(name, place).unwrap();
        assert_eq!(made.machine.as_deref(), Some("box"), "{name}");
        assert!(made.worktree.path.contains("/repos-app/"), "{}", made.worktree.path);
    }
    // With the other repository's alone, the host is not chosen, and is refused.
    keep(&["small"]);
    let here = make("here", None).unwrap();
    assert_eq!(here.machine, None);
    assert!(!here.placement.unwrap().contains("could not be told"));
    assert_eq!(make("there", Some("box")).unwrap_err().code, "host_repo_missing");
    // One whose clone cannot be told about is not said to be full.
    std::fs::create_dir(repos.join("broken")).unwrap();
    keep(&["broken"]);
    let unsure = make("unsure", None).unwrap();
    assert_eq!(unsure.machine, None);
    let why = unsure.placement.unwrap();
    assert!(why.contains("could not be told of box, which may have room"), "{why}");
}

/// Automatic fan-out placement passes over a host whose remembered clone has
/// another remote now (such as a fork that still has the run's base commit),
/// whether the clone was matched by its link or by its saved remote id. Naming
/// the host explicitly still uses it, matching `create_worktree --place`.
#[test]
fn a_fan_out_run_on_a_busy_mac_passes_over_a_clone_that_has_another_remote_now() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let upstream = "git@forge.test:team/App.git";
    let fork = "git@forge.test:someone/App.git";
    let clone = scratch.far_home.join("repos/app");
    git(Path::new(&scratch.repo()), &["remote", "set-url", "origin", upstream]);
    // The host clone still has the run's base commit, but its remote is now a fork.
    git(&clone, &["remote", "set-url", "origin", fork]);

    let hosts = scratch.dir.path().join("data/hosts.json");
    let mut saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&hosts).unwrap()).unwrap();
    saved["repos"][0]["remoteId"] =
        serde_json::json!(tempest_core::host_worktrees::RemoteId::of(upstream));
    saved["hostSettings"]["box"]["placement"]["maxWorkingAgents"] = 9.into();
    std::fs::write(&hosts, saved.to_string()).unwrap();

    let fan_out = |name: &str, place: Option<&str>| {
        scratch.busy_here();
        scratch.control().fan_out(tempest_control::types::FanOutParams {
            prompt: "Fix it".into(),
            contestants: vec![
                tempest_core::fan_out::ContestantSpec::new(AgentKind::Claude, None, None),
                tempest_core::fan_out::ContestantSpec::new(
                    AgentKind::Claude,
                    Some("opus".into()),
                    None,
                ),
            ],
            base: tempest_core::vcs::BaseSpec::Trunk,
            name: Some(name.into()),
            repo: None,
            from_agent_id: None,
            no_header: true,
            place: place.map(str::to_owned),
        })
    };

    // 1. Linked clone with saved remoteId: automatic placement skips the host.
    let stayed_linked = fan_out("linked-auto", None).unwrap();
    assert_eq!(stayed_linked.contestants.len(), 2);
    for contestant in &stayed_linked.contestants {
        assert!(!contestant.worktree_path.starts_with("ssh://"), "{}", contestant.worktree_path);
    }
    assert!(!scratch.far_home.join("tempest/worktrees").exists());

    // 2. Unlinked clone matched by saved remoteId alone: automatic placement skips it too.
    saved["repos"][0].as_object_mut().unwrap().remove("localRepo");
    std::fs::write(&hosts, saved.to_string()).unwrap();
    let stayed_by_id = fan_out("id-auto", None).unwrap();
    assert_eq!(stayed_by_id.contestants.len(), 2);
    for contestant in &stayed_by_id.contestants {
        assert!(!contestant.worktree_path.starts_with("ssh://"), "{}", contestant.worktree_path);
    }
    assert!(!scratch.far_home.join("tempest/worktrees").exists());

    // 3. Naming the host explicitly still uses its clone.
    let named = fan_out("named-box", Some("box")).unwrap();
    assert_eq!(named.contestants.len(), 2);
    for contestant in &named.contestants {
        assert!(contestant.worktree_path.starts_with("ssh://box/"), "{}", contestant.worktree_path);
    }

    // 4. Naming a reachable host whose saved clone path is no longer a main
    //    checkout (either a plain directory or deleted outright) returns
    //    `host_repo_missing` (400), not `host_unreachable` (503).
    std::fs::remove_dir_all(&clone).unwrap();
    let deleted = fan_out("deleted-clone", Some("box")).unwrap_err();
    assert_eq!(deleted.status, 400);
    assert_eq!(deleted.code, "host_repo_missing");

    std::fs::create_dir_all(&clone).unwrap();
    let plain = fan_out("plain-clone", Some("box")).unwrap_err();
    assert_eq!(plain.status, 400);
    assert_eq!(plain.code, "host_repo_missing");
}

/// If a host's clone is replaced or gets another remote between contestants of
/// one fan-out run, the next contestant stops before making a worktree there.
#[test]
fn a_fan_out_run_stops_if_a_host_clone_is_replaced_between_contestants() {
    let Some(scratch) = Scratch::start() else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let clone = scratch.far_home.join("repos/app");
    let quoted = tempest_core::agents::shell_quote(&clone.to_string_lossy());
    let settings = tempest_core::config::RepoSettings {
        prepare_script: format!("git -C {quoted} remote set-url origin git@forge.test:someone/App"),
        ..Default::default()
    };
    scratch.control().manager().save_repo_settings(&scratch.repo(), &settings).unwrap();

    let err = scratch
        .control()
        .fan_out(tempest_control::types::FanOutParams {
            prompt: "Fix it".into(),
            contestants: vec![
                tempest_core::fan_out::ContestantSpec::new(AgentKind::Claude, None, None),
                tempest_core::fan_out::ContestantSpec::new(
                    AgentKind::Claude,
                    Some("opus".into()),
                    None,
                ),
            ],
            base: tempest_core::vcs::BaseSpec::Trunk,
            name: Some("swap".into()),
            repo: None,
            from_agent_id: None,
            no_header: true,
            place: Some("box".into()),
        })
        .unwrap_err();
    assert_eq!(err.code, "workspace_create_failed");
    assert!(err.message.contains("was replaced or got another remote just now"), "{}", err.message);

    // Contestant 1 was checkpointed; contestant 2 was never created in the changed clone.
    let runs = scratch.control().fan_out_runs(None).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].contestants.len(), 1);
    let wt_dir = scratch.far_home.join("tempest/worktrees/repos-app");
    let entries: Vec<_> = std::fs::read_dir(&wt_dir).unwrap().collect();
    assert_eq!(entries.len(), 1, "only the first contestant worktree should exist");
}
