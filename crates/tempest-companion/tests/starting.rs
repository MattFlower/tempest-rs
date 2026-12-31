//! Starting agents and making worktrees through the real API with a paired
//! phone (docs/companion-api.md, "Starting work"), against a scratch
//! herdr-core, a scratch repository and a stand-in agent. Skipped when `hc`
//! is not installed.
//!
//! `RECORD_FIXTURES=1` also writes what was said, with ids and paths
//! replaced by fixed ones, to `schema/fixtures/`.

mod common;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempest_companion::auth::Limits;
use tempest_companion::hub::{self, CoreAddress, Hub};
use tempest_companion::{start, stream};
use tempest_control::service::{Caller, Control};
use tempest_control::types::{AgentKind as ControlKind, LaunchAgentParams};
use tempest_core::companion::Files;
use tempest_core::config::RepoSettings;
use tempest_hc::{HcClient, labels};

use common::{AGENT, Daemon, Phone, Scratch, kind, wait};

/// The stand-in, which first writes down what it was started with.
fn agent() -> String {
    let told = r#"#!/bin/sh
{ echo "started in $PWD"; for a in "$@"; do printf 'arg %s\n' "$a"; done; } >> "$0.log"
"#;
    AGENT.replacen("#!/bin/sh\n", told, 1)
}

struct Rig {
    scratch: Scratch,
    daemon: Daemon,
    phone: Phone,
    token: String,
    next: AtomicUsize,
}

impl Rig {
    async fn start(wait: Duration) -> Option<Rig> {
        let scratch = Scratch::start(&agent())?;
        let (daemon, phone, token) = daemon_on(&scratch, wait).await;
        Some(Rig { scratch, daemon, phone, token, next: AtomicUsize::new(0) })
    }

    fn body(&self, more: Value) -> Value {
        let mut body = more;
        let next = self.next.fetch_add(1, Ordering::Relaxed);
        body["requestId"] = format!("request-{next}").into();
        body["epoch"] = self.daemon.hub.epoch().into();
        body
    }

    async fn post(&self, path: &str, body: &Value) -> (u16, Value) {
        self.daemon.say(path, &self.token, body.clone()).await
    }

    async fn get(&self, path: &str) -> Value {
        let (status, reply) = self.daemon.get(path, Some(&self.token)).await;
        assert_eq!(status, 200, "{reply}");
        reply
    }

    /// The worktree the repository itself is.
    async fn worktree(&self) -> Value {
        self.get("/v1/worktrees").await["worktrees"][0].clone()
    }

    fn log(&self) -> Vec<String> {
        let log = self.scratch.dir.path().join("fake-agent.log");
        std::fs::read_to_string(log).unwrap_or_default().lines().map(str::to_owned).collect()
    }

    fn starts(&self) -> usize {
        self.log().iter().filter(|line| line.starts_with("started in ")).count()
    }

    fn git(&self, args: &[&str]) -> String {
        let done = Command::new("git").args(args).current_dir(self.scratch.repo()).output();
        let done = done.unwrap();
        assert!(done.status.success(), "git {args:?}");
        String::from_utf8(done.stdout).unwrap()
    }

    fn worktrees(&self) -> usize {
        self.git(&["worktree", "list"]).lines().count()
    }

    fn configure(&self, change: Value) {
        let path = self.scratch.dir.path().join("data/config.json");
        let mut config: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for (key, value) in change.as_object().unwrap() {
            config[key] = value.clone();
        }
        std::fs::write(path, config.to_string()).unwrap();
    }

    /// A program of this name that does nothing but wait.
    fn program(&self, name: &str) -> String {
        let path = self.scratch.dir.path().join(name);
        std::fs::write(&path, "#!/bin/sh\nexec sleep 60\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }
}

async fn daemon_on(scratch: &Scratch, wait_for: Duration) -> (Daemon, Phone, String) {
    let hub = Hub::new();
    let core = CoreAddress { socket: scratch.socket.clone() };
    hub::follow_core(hub.clone(), core.clone());
    // So seldom that whatever is seen of a new worktree, `Starts` told of.
    hub::follow_worktrees(hub.clone(), scratch.paths(), Duration::from_secs(3600));
    let daemon = Daemon::waiting(
        Files::of(&scratch.paths()),
        hub.clone(),
        core,
        Limits { approval: Duration::from_secs(10), ..Limits::default() },
        Duration::from_secs(15),
        stream::Limits::default(),
        wait_for,
    );
    let phone = Phone::new("Sam's iPhone");
    daemon.pair(&phone).await;
    let token = daemon.session(&phone).await.unwrap();
    wait("the hub to connect", || hub.is_connected() && !hub.worktrees().is_empty()).await;
    (daemon, phone, token)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_phone_starts_agents_and_makes_worktrees_once_each() {
    let Some(rig) = Rig::start(start::WAIT).await else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let mut fixtures: BTreeMap<&str, Value> = BTreeMap::new();
    rig.configure(json!({ "piPath": rig.program("pi") }));

    // What there is.
    let offered = rig.get("/v1/launch-options").await;
    let repo = &offered["repositories"][0];
    assert_eq!(
        (repo["path"].as_str(), repo["vcs"].as_str()),
        (Some(&*rig.scratch.repo()), Some("git"))
    );
    let agents = offered["agents"].as_array().unwrap();
    let offer = |kind: &str| agents.iter().find(|agent| agent["kind"] == kind).unwrap();
    assert!(offer("claude")["refused"].is_null() && offer("claude")["planMode"] == true);
    assert_eq!(offer("claude")["models"][0]["id"], "fable");
    assert_eq!(offer("pi")["refused"], "bypass_refused");

    // An agent in a worktree Tempest has. The answer is enough to open it.
    let here = rig.worktree().await;
    let prompt = "Look at the login\n--dangerously-skip-permissions 'quoted' $(touch pwned)";
    let launch = rig.body(json!({
        "worktreeId": here["id"],
        "agent": {
            "kind": "claude", "mode": "plan", "model": "opus", "effort": "high", "prompt": prompt,
        },
    }));
    let (first, second) =
        tokio::join!(rig.post("/v1/agents", &launch), rig.post("/v1/agents", &launch));
    assert_eq!((first.0, second.0), (200, 200), "{first:?} {second:?}");
    let (first, second) =
        if first.1["repeated"] == false { (first.1, second.1) } else { (second.1, first.1) };
    assert_eq!(
        (first["repeated"].as_bool(), second["repeated"].as_bool()),
        (Some(false), Some(true))
    );
    assert_eq!(first["agentId"], second["agentId"]);
    assert_eq!(first["state"], "done");
    assert_eq!(first["worktree"]["id"], here["id"]);
    let id = first["agentId"].as_str().unwrap().to_owned();
    assert_eq!(first["agent"]["id"], id.as_str());
    assert_eq!(first["agent"]["requestId"], launch["requestId"]);
    assert_eq!(first["agent"]["worktreeId"], here["id"]);
    wait("the agent to start", || rig.starts() == 1).await;
    // Told as the user would have, with nothing around it and nothing run.
    let log = rig.log();
    assert!(log.contains(&format!("started in {}", rig.scratch.repo())), "{log:?}");
    let args = log.iter().position(|line| line == "arg --").unwrap();
    assert_eq!(
        log[args + 1..args + 3],
        prompt
            .lines()
            .enumerate()
            .map(|(n, line)| { if n == 0 { format!("arg {line}") } else { line.to_owned() } })
            .collect::<Vec<_>>()
    );
    for option in ["--model", "opus", "--effort", "high", "--permission-mode", "plan"] {
        assert!(log[..args].contains(&format!("arg {option}")), "{option}: {log:?}");
    }
    assert!(!log[..args].iter().any(|line| line.contains("dangerously")), "{log:?}");
    assert!(!Path::new(&rig.scratch.repo()).join("pwned").exists());
    let terminal = rig.scratch.client.get(&rig.scratch.address_of(&id)).unwrap();
    assert_eq!(terminal.labels[labels::REQUEST], launch["requestId"].as_str().unwrap());
    assert!(!terminal.labels.contains_key(labels::FOCUS), "nothing takes focus");
    fixtures.insert("launch-request", launch.clone());
    fixtures.insert("start-reply-launched", first);

    // That id means that launch from then on, and nothing else.
    let mut other = launch.clone();
    other["agent"]["prompt"] = "something else".into();
    let (status, reused) = rig.post("/v1/agents", &other).await;
    assert_eq!((status, kind(&reused)), (409, "request_id_reused"));

    // A worktree, with a title, and an agent in it.
    let create = rig.body(json!({
        "repoId": repo["id"], "name": "fix-login", "title": "Fix the login",
        "branch": { "name": "sam/fix-login", "existing": false },
        "agent": {
            "kind": "claude", "mode": "normal", "model": null, "effort": null, "prompt": "hello",
        },
    }));
    let (status, made) = rig.post("/v1/worktrees", &create).await;
    assert_eq!((status, made["state"].as_str()), (200, Some("done")), "{made}");
    assert!(made["agentError"].is_null() && made["notes"] == json!([]), "{made}");
    assert_eq!(made["worktree"]["title"], "Fix the login");
    assert_eq!(made["worktree"]["repoId"], repo["id"]);
    assert_eq!(made["agent"]["worktreeId"], made["worktree"]["id"]);
    let path = made["worktree"]["path"].as_str().unwrap().to_owned();
    wait("the agent there", || rig.log().contains(&format!("started in {path}"))).await;
    assert_eq!(rig.git(&["-C", &path, "branch", "--show-current"]).trim(), "sam/fix-login");
    let (status, again) = rig.post("/v1/worktrees", &create).await;
    assert_eq!((status, again["repeated"].as_bool()), (200, Some(true)));
    assert_eq!(again["agentId"], made["agentId"]);
    assert_eq!((rig.starts(), rig.worktrees()), (2, 2));
    fixtures.insert("create-worktree-request", create.clone());
    fixtures.insert("start-reply-created", made);

    // Its name is taken now, whatever the case.
    for name in ["fix-login", "Fix-Login"] {
        let twice = rig.body(json!({ "repoId": repo["id"], "name": name }));
        let (status, exists) = rig.post("/v1/worktrees", &twice).await;
        assert_eq!((status, kind(&exists)), (409, "worktree_exists"));
        fixtures.insert("error-worktree-exists", exists);
    }

    // An existing branch must be there; no agent need be.
    rig.git(&["branch", "old-work"]);
    let branch = |name: &str, branch: &str| {
        rig.body(json!({
            "repoId": repo["id"], "name": name, "branch": { "name": branch, "existing": true },
        }))
    };
    let (status, missing) = rig.post("/v1/worktrees", &branch("none", "no-such")).await;
    assert_eq!((status, kind(&missing)), (404, "branch_not_found"));
    let (status, made) = rig.post("/v1/worktrees", &branch("old", "old-work")).await;
    assert_eq!((status, &made["agentId"]), (200, &Value::Null), "{made}");
    // git says no: that branch is out already. Nothing is left behind.
    let (status, failed) = rig.post("/v1/worktrees", &branch("again", "old-work")).await;
    assert_eq!((status, kind(&failed)), (409, "create_failed"), "{failed}");
    assert_eq!((rig.starts(), rig.worktrees()), (2, 3));
    fixtures.insert("error-create-failed", failed);
    fixtures.insert("launch-options", offered.clone());

    // Where Tempest's folder for worktrees is a link, the lists have them at
    // their real path, and so has the answer.
    let (real, link) =
        (rig.scratch.dir.path().join("elsewhere"), rig.scratch.dir.path().join("link"));
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    rig.configure(json!({ "workspaceRoot": link }));
    let linked = rig.body(json!({
        "repoId": repo["id"], "name": "linked", "agent": { "kind": "claude" },
    }));
    let (status, made) = rig.post("/v1/worktrees", &linked).await;
    assert_eq!((status, &made["agentError"]), (200, &Value::Null), "{made}");
    assert_eq!(made["worktree"]["name"], "linked", "{made}");
    assert_eq!(made["agent"]["worktreeId"], made["worktree"]["id"], "{made}");

    if std::env::var_os("RECORD_FIXTURES").is_some() {
        record(&rig, fixtures);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_worktree_is_waited_for_and_its_agents_failure_told() {
    let Some(rig) = Rig::start(Duration::from_millis(300)).await else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let repo = rig.get("/v1/launch-options").await["repositories"][0].clone();
    // A prepare script that waits until it is let go, and then takes the
    // agent away, so that starting it fails.
    let go = rig.scratch.dir.path().join("go");
    let agent = rig.scratch.dir.path().join("fake-agent");
    let script = format!(
        "while [ ! -e '{}' ]; do sleep 0.05; done; rm '{}'; echo no >&2; exit 3",
        go.display(),
        agent.display()
    );
    let mut control = rig.scratch.control();
    let of = rig.scratch.repo();
    let settings = RepoSettings { prepare_script: script, ..Default::default() };
    tokio::task::spawn_blocking(move || {
        control.manager().save_repo_settings(&of, &settings).unwrap()
    })
    .await
    .unwrap();

    let create = rig.body(json!({
        "repoId": repo["id"], "name": "slow", "agent": { "kind": "claude", "prompt": "hello" },
    }));
    let (status, going) = rig.post("/v1/worktrees", &create).await;
    assert_eq!((status, going["state"].as_str()), (202, Some("working")), "{going}");
    let (status, still) = rig.post("/v1/worktrees", &create).await;
    assert_eq!((status, still["repeated"].as_bool()), (202, Some(true)));
    // Another request for the same name meanwhile makes nothing of its own.
    let other = rig.body(json!({ "repoId": repo["id"], "name": "Slow" }));
    let (status, exists) = rig.post("/v1/worktrees", &other).await;
    assert_eq!((status, kind(&exists)), (409, "worktree_exists"));

    std::fs::write(&go, "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let done = loop {
        let (status, reply) = rig.post("/v1/worktrees", &create).await;
        if status == 200 {
            break reply;
        }
        assert_eq!(status, 202, "{reply}");
        assert!(Instant::now() < deadline, "never done");
    };
    // The worktree is there and its agent is not, and both are said.
    assert_eq!(done["worktree"]["name"], "slow", "{done}");
    assert_eq!(done["agentError"]["kind"], "launch_failed", "{done}");
    assert!(done["agentId"].is_null() && done["agent"].is_null());
    assert_eq!(done["notes"].as_array().unwrap().len(), 1, "{done}");
    assert_eq!((rig.starts(), rig.worktrees()), (0, 2));
    if std::env::var_os("RECORD_FIXTURES").is_some() {
        let fixtures =
            BTreeMap::from([("start-reply-working", going), ("start-reply-agent-failed", done)]);
        record(&rig, fixtures);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_daemon_starts_nothing_again_and_can_tell_what_was() {
    let Some(rig) = Rig::start(start::WAIT).await else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let here = rig.worktree().await;
    let launch = rig.body(json!({ "worktreeId": here["id"], "agent": { "kind": "claude" } }));
    let (status, first) = rig.post("/v1/agents", &launch).await;
    assert_eq!(status, 200, "{first}");
    wait("the agent to start", || rig.starts() == 1).await;

    // One told to stop finishes and takes no more.
    let starts = rig.daemon.starts.clone();
    tokio::task::spawn_blocking(move || starts.finish(Duration::from_secs(5))).await.unwrap();
    let late = rig.body(json!({ "worktreeId": here["id"], "agent": { "kind": "claude" } }));
    let (status, refused) = rig.post("/v1/agents", &late).await;
    assert_eq!((status, kind(&refused)), (503, "too_busy"));

    let Rig { scratch, daemon, .. } = rig;
    drop(daemon);
    let (next, _, token) = daemon_on(&scratch, start::WAIT).await;
    let (status, refused) = next.say("/v1/agents", &token, launch.clone()).await;
    assert_eq!((status, kind(&refused)), (409, "epoch_changed"));
    // What the phone looks for then.
    let hub = next.hub.clone();
    wait("the agent to be listed", || !hub.agents().is_empty()).await;
    let (_, listed) = next.get("/v1/agents", Some(&token)).await;
    assert_eq!(listed["agents"][0]["requestId"], launch["requestId"]);
    assert_eq!(listed["agents"][0]["id"], first["agentId"]);
    let log = std::fs::read_to_string(scratch.dir.path().join("fake-agent.log")).unwrap();
    assert_eq!(log.matches("started in ").count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_that_could_be_in_bypass_is_not_started() {
    let Some(rig) = Rig::start(start::WAIT).await else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let here = rig.worktree().await;
    let repo = rig.get("/v1/launch-options").await["repositories"][0].clone();
    let start =
        |kind: &str| rig.body(json!({ "worktreeId": here["id"], "agent": { "kind": kind } }));

    // Tempest's own default for Claude: left out, and locked out.
    rig.configure(json!({ "claudeArgs": ["--dangerously-skip-permissions", "--verbose"] }));
    // Nor does a field that is not there to ask with do anything.
    let mut asks = start("claude");
    for field in ["permissionMode", "permission_mode", "args"] {
        asks["agent"][field] = "bypassPermissions".into();
        asks[field] = "bypassPermissions".into();
    }
    let (status, reply) = rig.post("/v1/agents", &asks).await;
    assert_eq!(status, 200, "{reply}");
    wait("the agent to start", || rig.starts() == 1).await;
    let log = rig.log();
    assert!(!log.iter().any(|line| line.contains("bypass")), "{log:?}");
    assert!(log.contains(&"arg --verbose".into()), "{log:?}");
    assert!(!log.iter().any(|line| line.contains("dangerously")), "{log:?}");
    let settings = log.iter().position(|line| line == "arg --settings").unwrap() + 1;
    let settings = log[settings].strip_prefix("arg ").unwrap();
    let settings: Value =
        serde_json::from_str(&std::fs::read_to_string(settings).unwrap()).unwrap();
    assert_eq!(settings["permissions"]["disableBypassPermissionsMode"], "disable");

    // What that agent starts with Tempest's tools, which it is not asked
    // about, is held to the same; and what that starts.
    let mut asks = reply["agentId"].as_str().unwrap().to_owned();
    rig.configure(json!({ "piPath": rig.program("pi") }));
    for generation in 2..=3 {
        let client = HcClient::connect_socket(&rig.scratch.socket).unwrap();
        let caller =
            Caller { agent_id: Some(asks.clone()), cwd: rig.scratch.repo(), ..Default::default() };
        let mut control = Control::new(client, rig.scratch.paths(), caller);
        let of = |agent| LaunchAgentParams { agent: Some(agent), ..Default::default() };
        let (refused, launched) = tokio::task::spawn_blocking(move || {
            let refused = control.launch(of(ControlKind::Pi)).unwrap_err();
            (refused, control.launch(of(ControlKind::Claude)).unwrap())
        })
        .await
        .unwrap();
        assert_eq!(refused.code, "bypass_refused");
        wait("the next agent to start", || rig.starts() == generation).await;
        let log = rig.log();
        assert!(!log.iter().any(|line| line.contains("dangerously")), "{log:?}");
        asks = launched.id;
    }

    // Settings that would undo that, an agent with nothing to keep, and one
    // that will not say.
    rig.configure(json!({
        "claudeArgs": ["--settings", "/tmp/mine.json"],
        "piPath": rig.program("pi"),
        "codexPath": rig.program("codex"),
        "codexArgs": ["--profile", "mine"],
    }));
    for agent in ["claude", "pi", "codex"] {
        let (status, reply) = rig.post("/v1/agents", &start(agent)).await;
        assert_eq!((status, kind(&reply)), (409, "bypass_refused"), "{agent}: {reply}");
        // And no worktree is made for one.
        let create = rig.body(json!({
            "repoId": repo["id"], "name": "never", "agent": { "kind": agent },
        }));
        let (status, reply) = rig.post("/v1/worktrees", &create).await;
        assert_eq!((status, kind(&reply)), (409, "bypass_refused"), "{agent}: {reply}");
    }
    rig.configure(json!({ "codexArgs": [] }));
    let (status, reply) = rig.post("/v1/agents", &start("codex")).await;
    assert_eq!((status, kind(&reply)), (409, "bypass_refused"), "{reply}");
    assert_eq!((rig.starts(), rig.worktrees()), (3, 1));

    // One that is not there.
    rig.configure(json!({ "vibePath": "/nonexistent/vibe" }));
    if tempest_core::config::PathResolver::default().resolve("vibe", None).is_err() {
        let (status, reply) = rig.post("/v1/agents", &start("vibe")).await;
        assert_eq!((status, kind(&reply)), (409, "agent_not_available"));
    }
    // A phone that has been removed starts nothing.
    rig.daemon.files.remove_phone(&rig.phone.id).unwrap();
    rig.configure(json!({ "claudeArgs": [] }));
    let removed = || async {
        let (status, _) = rig.post("/v1/agents", &start("claude")).await;
        status == 401
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while !removed().await {
        assert!(Instant::now() < deadline, "a removed phone is still let in");
    }
}

/// Write the fixtures with what changes from run to run made fixed.
fn record(rig: &Rig, fixtures: BTreeMap<&str, Value>) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("schema").join("fixtures");
    let scratch = rig.scratch.dir.path().canonicalize().unwrap();
    let hub: &Arc<Hub> = &rig.daemon.hub;
    let mut fixed: Vec<(String, String)> = vec![
        (rig.scratch.repo(), "/Users/demo/code/app".into()),
        (scratch.to_string_lossy().into_owned(), "/Users/demo".into()),
        (rig.scratch.dir.path().to_string_lossy().into_owned(), "/Users/demo".into()),
        // As in the folder its worktrees are in.
        (scratch.file_name().unwrap().to_string_lossy().into_owned(), "code".into()),
        (hub.epoch().to_owned(), "5e1f0c9a3b7d".into()),
    ];
    let worktrees = hub.worktrees();
    // A repository's own worktree shares its id, so repositories go first.
    fixed.extend(worktrees.iter().map(|worktree| (worktree.repo_id.clone(), "repo-1".into())));
    for (n, worktree) in worktrees.into_iter().enumerate() {
        fixed.push((worktree.id, format!("worktree-{}", n + 1)));
    }
    for (n, agent) in hub.agents().into_iter().enumerate() {
        fixed.push((agent.id, format!("0b6f1d2e-8c4a-4f3b-9e7d-5a2c1b0e9f8{n}")));
    }
    for (name, mut fixture) in fixtures {
        if name == "launch-options" {
            // Only what is the same on every Mac.
            let agents = fixture["agents"].as_array_mut().unwrap();
            agents.retain(|agent| agent["kind"] == "claude" || agent["kind"] == "pi");
        }
        for time in ["statusSince", "createdAt"] {
            if fixture["agent"]["id"].is_string() {
                fixture["agent"][time] = 1_796_000_000_000u64.into();
            }
        }
        let mut text = serde_json::to_string_pretty(&fixture).unwrap();
        for (from, to) in &fixed {
            text = text.replace(from.as_str(), to);
        }
        text.push('\n');
        std::fs::write(dir.join(format!("{name}.json")), text).unwrap();
    }
}
