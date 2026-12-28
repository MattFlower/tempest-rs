//! Reading and answering agents through the real API with a paired phone
//! (docs/companion-api.md, "Reading and answering an agent"), against a
//! scratch herdr-core and a stand-in agent. Skipped when `hc` is not
//! installed.
//!
//! `RECORD_FIXTURES=1` also writes what was said, with ids and hashes
//! replaced by fixed ones, to `schema/fixtures/`.

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempest_companion::auth::Limits;
use tempest_companion::hub::{self, CoreAddress, Hub};
use tempest_control::types::{AgentKind, LaunchAgentParams};
use tempest_core::companion::Files;
use tempest_hc::{RunParams, ScratchCore, find_hc, labels, skipped_for_old_hc};

use common::{AGENT, Daemon, Phone, Scratch, kind};

/// The first herdr-core that withdraws a message when whoever sent it hangs
/// up. Messages are refused with an older one.
const WITHDRAWS: [u32; 3] = [0, 1, 20];

struct Rig {
    scratch: Scratch,
    daemon: Daemon,
    phone: Phone,
    token: String,
    epoch: String,
    next: AtomicUsize,
}

impl Rig {
    async fn start() -> Option<Rig> {
        Rig::start_with(|scratch| scratch.socket.clone()).await
    }

    /// With the daemon talking to herdr-core at the socket `core` gives.
    async fn start_with(core: impl FnOnce(&Scratch) -> PathBuf) -> Option<Rig> {
        let scratch = Scratch::start(AGENT)?;
        let hub = Hub::new();
        let core = CoreAddress { socket: core(&scratch) };
        hub::follow_core(hub.clone(), core.clone());
        hub::follow_worktrees(hub.clone(), scratch.paths(), Duration::from_millis(100));
        hub::follow_saved(hub.clone(), scratch.paths(), Duration::from_millis(250));
        let limits = Limits { approval: Duration::from_secs(10), ..Limits::default() };
        let files = Files::of(&scratch.paths());
        let daemon = Daemon::on(files, hub.clone(), core, limits, Duration::from_secs(15));
        let phone = Phone::new("Sam's iPhone");
        daemon.pair(&phone).await;
        let token = daemon.session(&phone).await.unwrap();
        wait("the hub to connect", || hub.is_connected()).await;
        let epoch = hub.epoch().to_owned();
        Some(Rig { scratch, daemon, phone, token, epoch, next: AtomicUsize::new(0) })
    }

    async fn launch(&self) -> String {
        let mut control = self.scratch.control();
        let params = LaunchAgentParams { agent: Some(AgentKind::Claude), ..Default::default() };
        let launched =
            tokio::task::spawn_blocking(move || control.launch(params).unwrap()).await.unwrap();
        self.until(&launched.id, "ready", |screen| {
            text(screen).contains("ready") && screen["inputRefused"].is_null()
        })
        .await;
        launched.id
    }

    async fn screen(&self, id: &str) -> Value {
        let (status, reply) =
            self.daemon.get(&format!("/v1/agents/{id}/screen"), Some(&self.token)).await;
        assert_eq!(status, 200, "{reply}");
        reply
    }

    /// Poll the screen, as a phone does, until it is as wanted.
    async fn until(&self, id: &str, what: &str, wanted: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let (status, reply) =
                self.daemon.get(&format!("/v1/agents/{id}/screen"), Some(&self.token)).await;
            if status == 200 && wanted(&reply) {
                return reply;
            }
            assert!(Instant::now() < deadline, "never {what}: {reply:#}");
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }

    async fn at(&self, id: &str, status: &str) -> Value {
        self.until(id, status, |screen| screen["status"] == status).await
    }

    fn body(&self, more: Value) -> Value {
        let mut body = more;
        let next = self.next.fetch_add(1, Ordering::Relaxed);
        body["requestId"] = format!("request-{next}").into();
        body["epoch"] = self.epoch.clone().into();
        body
    }

    async fn say(&self, id: &str, what: &str, body: &Value) -> (u16, Value) {
        self.daemon.say(&format!("/v1/agents/{id}/{what}"), &self.token, body.clone()).await
    }

    async fn send(&self, id: &str, text: &str) -> (u16, Value) {
        self.say(id, "send", &self.body(json!({ "text": text }))).await
    }

    async fn key(&self, id: &str, shown: &Value, key: &str) -> (u16, Value) {
        self.say(id, "keys", &self.body(json!({ "screen": shown["screen"], "key": key }))).await
    }

    async fn interrupt(&self, id: &str) -> (u16, Value) {
        self.say(id, "interrupt", &self.body(json!({}))).await
    }

    /// Every way to type into `id` is refused, as `expected`.
    async fn nothing_can_be_typed(&self, id: &str, status: u16, expected: &str) {
        let mut shown = self.screen_of_anything(id).await;
        if shown["screen"].is_null() {
            shown["screen"] = "none".into();
        }
        for (what, (code, reply)) in [
            ("send", self.send(id, "touch pwned").await),
            ("keys", self.key(id, &shown, "enter").await),
            ("esc", self.key(id, &shown, "esc").await),
            ("interrupt", self.interrupt(id).await),
        ] {
            assert_eq!((code, kind(&reply)), (status, expected), "{what}: {reply}");
        }
    }

    async fn screen_of_anything(&self, id: &str) -> Value {
        self.daemon.get(&format!("/v1/agents/{id}/screen"), Some(&self.token)).await.1
    }

    fn log(&self) -> Vec<String> {
        let log = self.scratch.dir.path().join("fake-agent.log");
        std::fs::read_to_string(log).unwrap_or_default().lines().map(str::to_owned).collect()
    }

    fn logged(&self, line: &str) -> usize {
        self.log().iter().filter(|logged| *logged == line).count()
    }
}

fn text(screen: &Value) -> &str {
    screen["text"].as_str().unwrap_or_default()
}

#[track_caller]
fn typed((status, reply): (u16, Value)) {
    assert_eq!(status, 200, "{reply}");
}

async fn wait(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "never {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_phone_reads_and_answers_an_agent() {
    if skipped_for_old_hc(WITHDRAWS) {
        return;
    }
    let Some(rig) = Rig::start().await else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let mut fixtures: BTreeMap<&str, Value> = BTreeMap::new();
    let id = rig.launch().await;

    // Read it. Nothing having changed, the next answer is short.
    let shown = rig.at(&id, "idle").await;
    assert_eq!(shown["epoch"], rig.epoch.as_str());
    assert!(shown["inputRefused"].is_null(), "{shown}");
    let since = shown["version"].as_str().unwrap();
    let path = format!("/v1/agents/{id}/screen?since={since}");
    let (_, same) = rig.daemon.get(&path, Some(&rig.token)).await;
    assert_eq!((same["unchanged"].as_bool(), &same["text"]), (Some(true), &Value::Null));
    assert_eq!(same["screen"], shown["screen"]);
    fixtures.insert("agent-screen", shown);
    fixtures.insert("agent-screen-unchanged", same);

    // Send it a message: exactly that, with no word of who from. The same
    // request again, at once or later, types nothing more.
    let hello = rig.body(json!({ "text": "hello there" }));
    let (first, second) = tokio::join!(rig.say(&id, "send", &hello), rig.say(&id, "send", &hello));
    assert_eq!((first.0, second.0), (200, 200), "{first:?} {second:?}");
    let repeats = [&first.1, &second.1].map(|reply| reply["repeated"].as_bool().unwrap());
    assert!(repeats.contains(&true) && repeats.contains(&false), "{repeats:?}");
    wait("typed", || rig.logged("line hello there") == 1).await;
    let (status, again) = rig.say(&id, "send", &hello).await;
    assert_eq!((status, again["repeated"].as_bool()), (200, Some(true)));
    let mut other = hello.clone();
    other["text"] = "something else".into();
    let (status, reused) = rig.say(&id, "send", &other).await;
    assert_eq!((status, kind(&reused)), (409, "request_id_reused"));
    fixtures.insert("send-request", hello);
    fixtures.insert("input-reply", if repeats[0] { second.1 } else { first.1 });
    fixtures.insert("input-reply-repeated", again);
    fixtures.insert("error-request-id-reused", reused);

    // It finished a turn nobody has looked at; the phone has now. Marking
    // an older one, or one that has not happened, does nothing.
    let unseen = rig.at(&id, "finishedUnseen").await;
    let turn = unseen["turn"].as_u64().unwrap();
    assert!(turn > 0);
    let (status, _) = rig.say(&id, "seen", &json!({ "turn": turn + 1 })).await;
    assert_eq!(status, 400);
    let seen = json!({ "turn": turn });
    let (status, reply) = rig.say(&id, "seen", &seen).await;
    assert_eq!((status, reply["seenTurn"].as_u64()), (200, Some(turn)));
    fixtures.insert("seen-request", seen);
    fixtures.insert("seen-reply", reply);
    rig.at(&id, "idle").await;
    let address = rig.scratch.address_of(&id);
    let label = rig.scratch.client.get(&address).unwrap().labels[labels::SEEN].clone();
    assert_eq!(label, turn.to_string(), "the desktop's own label");
    // A turn that finishes after the phone looked stays unseen.
    typed(rig.send(&id, "more").await);
    rig.until(&id, "a later turn", |screen| {
        screen["status"] == "finishedUnseen" && screen["turn"].as_u64() > Some(turn)
    })
    .await;
    let (_, reply) = rig.say(&id, "seen", &json!({ "turn": turn })).await;
    assert_eq!(reply["seenTurn"].as_u64(), Some(turn));
    assert_eq!(rig.screen(&id).await["status"], "finishedUnseen");
    let (_, reply) = rig.say(&id, "seen", &json!({ "turn": 0 })).await;
    assert_eq!(reply["seenTurn"].as_u64(), Some(turn), "it never goes back");

    // At a prompt a message is refused, and a key answers it, though the
    // dot beside it blinks.
    typed(rig.send(&id, "twice").await);
    let asks = rig
        .until(&id, "asked", |screen| {
            screen["status"] == "needsInput" && text(screen).contains("run one")
        })
        .await;
    assert_eq!(asks["needs"], "permission");
    let (status, refused) = rig.send(&id, "yes please").await;
    assert_eq!((status, kind(&refused)), (409, "agent_needs_input"));
    fixtures.insert("error-agent-needs-input", refused);
    tokio::time::sleep(Duration::from_millis(700)).await;
    let mut press = rig.body(json!({ "screen": asks["screen"], "key": "1" }));
    let (status, reply) = rig.say(&id, "keys", &press).await;
    assert_eq!((status, reply["repeated"].as_bool()), (200, Some(false)), "{reply}");
    wait("answered", || rig.logged("yes one") == 1).await;
    // It asks again straight after. The retry of that key, and the second
    // tap of a double tap, do not answer what the user has not seen.
    rig.until(&id, "asked again", |screen| text(screen).contains("run two")).await;
    let (status, reply) = rig.say(&id, "keys", &press).await;
    assert_eq!((status, reply["repeated"].as_bool()), (200, Some(true)));
    let (status, refused) = rig.key(&id, &asks, "1").await;
    assert_eq!((status, kind(&refused)), (409, "screen_changed"));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!((rig.logged("key 1"), rig.logged("yes two")), (1, 0));
    fixtures.insert("agent-screen-prompt", asks);
    fixtures.insert("error-screen-changed", refused);
    press["screen"] = rig.screen(&id).await["screen"].clone();
    press["requestId"] = "another-request".into();
    press["key"] = "esc".into();
    assert_eq!(rig.say(&id, "keys", &press).await.0, 200);
    wait("refused", || rig.logged("no two") == 1).await;
    fixtures.insert("keys-request", press);

    // Interrupt: this one, like Claude in vim mode, wants Esc twice.
    rig.until(&id, "done", |screen| screen["status"] == "finishedUnseen").await;
    typed(rig.send(&id, "long").await);
    rig.at(&id, "working").await;
    let stop = rig.body(json!({}));
    let (status, stopped) = rig.say(&id, "interrupt", &stop).await;
    assert_eq!((status, stopped["stopped"].as_bool()), (200, Some(true)), "{stopped}");
    assert_eq!(rig.logged("key esc"), 3);
    // One that has stopped is left alone.
    let (_, idle) = rig.interrupt(&id).await;
    assert_eq!(idle["stopped"], true);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(rig.logged("key esc"), 3);
    fixtures.insert("interrupt-request", stop);
    fixtures.insert("input-reply-interrupt", stopped);

    // History reaches above the screen.
    typed(rig.send(&id, "lines").await);
    rig.until(&id, "sixty rows", |screen| text(screen).contains("did lines")).await;
    let path = format!("/v1/agents/{id}/history?lines=200");
    let (status, history) = rig.daemon.get(&path, Some(&rig.token)).await;
    assert_eq!(status, 200, "{history}");
    assert!(text(&history).contains("row 1\n") && text(&history).contains("row 60"));
    let (_, few) =
        rig.daemon.get(&format!("/v1/agents/{id}/history?lines=0"), Some(&rig.token)).await;
    assert!(text(&few).len() < text(&history).len());
    let (status, _) =
        rig.daemon.get(&format!("/v1/agents/{id}/history?lines=-1"), Some(&rig.token)).await;
    assert_eq!(status, 400);
    fixtures.insert("agent-history", history);

    // Another run of the daemon does not know what this one typed.
    let mut stale = rig.body(json!({ "text": "never" }));
    stale["epoch"] = "an-earlier-run".into();
    let (status, refused) = rig.say(&id, "send", &stale).await;
    assert_eq!((status, kind(&refused)), (409, "epoch_changed"));
    fixtures.insert("error-epoch-changed", refused);
    // Nor does a phone without a session get anywhere.
    let (status, _) = rig.daemon.say(&format!("/v1/agents/{id}/send"), "stranger", stale).await;
    assert_eq!(status, 401);
    assert_eq!(rig.logged("line never"), 0);

    // Ended: it can be read, and not answered.
    typed(rig.send(&id, "quit").await);
    let ended = rig.at(&id, "exited").await;
    assert_eq!(ended["inputRefused"], "agent_not_running");
    rig.nothing_can_be_typed(&id, 409, "agent_not_running").await;
    let (_, refused) = rig.send(&id, "x").await;
    fixtures.insert("error-agent-not-running", refused);
    let (status, missing) = rig.send("nobody", "x").await;
    assert_eq!((status, kind(&missing)), (404, "agent_not_found"));
    fixtures.insert("error-agent-not-found", missing);

    let id2 = rig.launch().await;
    typed(rig.send(&id2, "become-a-shell").await);
    rig.until(&id2, "a shell", |screen| screen["inputRefused"] == "shell_input_off").await;
    let (_, refused) = rig.send(&id2, "x").await;
    fixtures.insert("error-shell-input-off", refused);
    if std::env::var_os("RECORD_FIXTURES").is_some() {
        record(&rig, &[id, id2], fixtures);
    }
}

/// Never a shell: the five ways one might be reached.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_typed_into_a_shell() {
    if skipped_for_old_hc(WITHDRAWS) {
        return;
    }
    let Some(rig) = Rig::start().await else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    // A shell tab, and one that claims to be an agent by its labels.
    for (name, kind_label, refusal) in
        [("shell-1", "shell", "not_an_agent"), ("sham-1", "claude", "")]
    {
        let of = BTreeMap::from([
            (labels::OWNER.to_owned(), "1".to_owned()),
            (labels::TERMINAL.to_owned(), name.to_owned()),
            (labels::KIND.to_owned(), kind_label.to_owned()),
            (labels::WORKTREE.to_owned(), rig.scratch.repo()),
        ]);
        let run = RunParams {
            argv: vec!["/bin/sh".into()],
            cwd: Some(rig.scratch.repo()),
            labels: of,
            cols: 80,
            rows: 24,
            ..Default::default()
        };
        rig.scratch.client.run(run).unwrap();
        let reply = rig.screen_of_anything(name).await;
        assert_eq!(kind(&reply), refusal, "{reply}");
        rig.nothing_can_be_typed(name, 403, "shell_input_off").await;
    }
    // An agent that became a shell, and one that started one over itself:
    // both are labelled as running agents still.
    for how in ["become-a-shell", "start-a-shell"] {
        let id = rig.launch().await;
        typed(rig.send(&id, how).await);
        rig.until(&id, how, |screen| screen["inputRefused"] == "shell_input_off").await;
        let address = rig.scratch.address_of(&id);
        let terminal = rig.scratch.client.get(&address).unwrap();
        assert!(terminal.is_live() && terminal.labels[labels::KIND] == "claude");
        rig.nothing_can_be_typed(&id, 403, "shell_input_off").await;
        // Nor is it scrolled.
        let (status, history) =
            rig.daemon.get(&format!("/v1/agents/{id}/history"), Some(&rig.token)).await;
        assert_eq!((status, history["complete"].as_bool()), (200, Some(false)));
        rig.scratch.client.kill(&address).unwrap();
    }
    // What the agent itself would run in a shell.
    let id = rig.launch().await;
    for message in
        ["!touch pwned", "  ! touch pwned", "\n!touch pwned", "\u{1b}!touch pwned", "！ls"]
    {
        let (status, reply) = rig.send(&id, message).await;
        assert_eq!((status, kind(&reply)), (403, "shell_input_off"), "{message:?}");
    }
    // And its prompt when it is in that mode, which Esc leaves.
    typed(rig.send(&id, "bang").await);
    let shown =
        rig.until(&id, "in shell mode", |screen| screen["inputRefused"] == "shell_input_off").await;
    for key in ["enter", "y", "up", "space"] {
        let (status, reply) = rig.key(&id, &shown, key).await;
        assert_eq!((status, kind(&reply)), (403, "shell_input_off"), "{key}");
    }
    let (status, reply) = rig.send(&id, "touch pwned").await;
    assert_eq!((status, kind(&reply)), (403, "shell_input_off"));
    assert!(!rig.log().iter().any(|line| line.contains("pwned")), "{:?}", rig.log());
    assert!(!Path::new(&rig.scratch.repo()).join("pwned").exists());

    // A prompt the agent does not report: no message is typed at it.
    let id = rig.launch().await;
    typed(rig.send(&id, "trust").await);
    let asks = rig.until(&id, "asked", |screen| text(screen).contains("Trust")).await;
    let (status, reply) = rig.send(&id, "hello").await;
    assert_eq!((status, kind(&reply)), (409, "agent_needs_input"));
    typed(rig.key(&id, &asks, "enter").await);
    wait("trusted", || rig.logged("trusted ") == 1).await;

    // A removed phone types nothing more.
    rig.daemon.files.remove_phone(&rig.phone.id).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while rig.send(&id, "after").await.0 != 401 {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A tab on the Mac, whose picture nobody needs.
struct Nothing;

impl tempest_hc::AttachSink for Nothing {
    fn data(&mut self, _bytes: &[u8]) {}
    fn closed(&mut self, _reason: Value) {}
}

/// A message that waits for a draft on the Mac is withdrawn if the agent
/// turns into a shell meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_message_is_not_typed_into_what_became_a_shell() {
    if skipped_for_old_hc(WITHDRAWS) {
        return;
    }
    let Some(rig) = Rig::start().await else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let id = rig.launch().await;
    let address = rig.scratch.address_of(&id);
    // Somebody types on the Mac, and stops half way.
    let draft = rig.scratch.client.attach(&address, 80, 24, 0, Box::new(Nothing)).unwrap();
    typed(rig.send(&id, "soon-a-shell").await);
    draft.write(b"half a thought");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (status, reply) = rig.send(&id, "touch pwned").await;
    assert_eq!((status, kind(&reply)), (409, "delivery_unknown"), "{reply}");
    let message = reply["error"]["message"].as_str().unwrap();
    assert!(message.contains("withdrawn. It may or may not have been typed"), "{message}");
    // With the draft out of the way, nothing is left to be typed.
    draft.write(b"\x15\r");
    tokio::time::sleep(Duration::from_secs(2)).await;
    let after = rig.screen(&id).await;
    assert_eq!(after["inputRefused"], "shell_input_off");
    assert!(!text(&after).contains("touch pwned"), "{after:#}");
    assert!(!Path::new(&rig.scratch.repo()).join("pwned").exists());
}

/// A herdr-core that would type a message after it was withdrawn is given
/// none. What waits for nobody still goes through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_message_is_left_with_a_core_that_would_not_withdraw_it() {
    let Some(rig) = Rig::start_with(|scratch| scratch._core.claiming_version("0.1.19")).await
    else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let id = rig.launch().await;
    let (status, reply) = rig.send(&id, "touch pwned").await;
    assert_eq!((status, kind(&reply)), (409, "herdr_core_too_old"), "{reply}");
    let message = reply["error"]["message"].as_str().unwrap();
    assert!(message.contains("`HC_SESSION=spoilt-"), "names the core's session: {message}");
    // Nor when shells may be typed into: a removed phone's is withdrawn too.
    rig.daemon.allow_shells(true);
    let (status, reply) = rig.send(&id, "touch pwned").await;
    assert_eq!((status, kind(&reply)), (409, "herdr_core_too_old"), "{reply}");
    rig.daemon.allow_shells(false);
    // Longer than a message waits for nobody to be typing.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(rig.log().is_empty(), "{:?}", rig.log());
    let shown = rig.screen(&id).await;
    typed(rig.key(&id, &shown, "enter").await);
    wait("the key to arrive", || rig.logged("line ") == 1).await;
}

/// Another machine, `far`: a second core, reached by a command instead of ssh.
struct Far {
    core: ScratchCore,
    /// Somebody at that machine, whatever becomes of the connection to it.
    there: tempest_hc::HcClient,
    link: PathBuf,
    root: tempfile::TempDir,
}

impl Far {
    async fn start(rig: &Rig) -> Far {
        Far::start_with(rig, |_| None).await
    }

    /// With the directory `first` gives, if any, before all others on the
    /// `PATH` of what runs there.
    async fn start_with(rig: &Rig, first: impl FnOnce(&Path) -> Option<PathBuf>) -> Far {
        let path = std::env::var("PATH").unwrap_or_default();
        let hc = find_hc(&path).unwrap();
        let root = tempfile::Builder::new().prefix("tqf").tempdir_in("/tmp").unwrap();
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!("tqf-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let core = ScratchCore::watch_far(&hc, &name, root.path(), &rig.scratch._core);
        let socket = core.socket();
        let first = first(root.path());
        let started = std::process::Command::new(&hc)
            .args(["server", "start"])
            .env("HC_SESSION", &name)
            .env("XDG_STATE_HOME", root.path())
            .env_remove("XDG_RUNTIME_DIR")
            .env("HC_SOCKET", &socket)
            .env("PATH", first.map_or(path.clone(), |dir| format!("{}:{path}", dir.display())))
            .output()
            .unwrap();
        assert!(started.status.success());
        let link = root.path().join("link.sh");
        std::fs::write(
            &link,
            format!(
                "unset XDG_RUNTIME_DIR HC_SOCKET HC_SESSION\nXDG_STATE_HOME={} HC_SOCKET={} exec sh -c \"$1\"\n",
                root.path().display(),
                socket.display()
            ),
        )
        .unwrap();
        let client = &rig.scratch.client;
        client.add_machine_via(&format!("sh {}", link.display()), "far", Some(&name)).unwrap();
        wait("connected", || {
            client
                .machines()
                .is_ok_and(|all| all.iter().any(|m| m.name == "far" && m.is_connected()))
        })
        .await;
        let there = core.connect().unwrap();
        Far { core, there, link, root }
    }

    /// Start an agent there with this id.
    async fn launch(&self, rig: &Rig, id: &str) {
        let agent = rig.scratch.dir.path().join("fake-agent");
        let run = RunParams {
            argv: vec!["/bin/sh".into(), "-lic".into(), format!("exec '{}'", agent.display())],
            cwd: Some("/tmp".into()),
            labels: BTreeMap::from([
                (labels::OWNER.to_owned(), "1".to_owned()),
                (labels::TERMINAL.to_owned(), id.to_owned()),
                (labels::KIND.to_owned(), "claude".to_owned()),
                (labels::WORKTREE.to_owned(), "ssh://far/tmp".to_owned()),
            ]),
            cols: 80,
            rows: 24,
            on: Some("far".into()),
            ..Default::default()
        };
        rig.scratch.client.run(run).unwrap();
        rig.until(id, "ready", |screen| {
            text(screen).contains("ready") && screen["inputRefused"].is_null()
        })
        .await;
    }

    /// Type into an agent at that machine itself.
    fn typist(&self, rig: &Rig, id: &str) -> tempest_hc::Attachment {
        let address = rig.scratch.address_of(id);
        let address = address.strip_prefix("far/").unwrap();
        self.there.attach(address, 80, 24, 0, Box::new(Nothing)).unwrap()
    }
}

/// An agent on another machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_on_hosts_are_read_and_answered_too() {
    if skipped_for_old_hc(WITHDRAWS) {
        return;
    }
    let Some(rig) = Rig::start().await else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let far = Far::start(&rig).await;
    let id = "far-agent-1";
    far.launch(&rig, id).await;
    let (status, reply) = rig.send(id, "ask").await;
    assert_eq!(status, 200, "{reply}");
    let asks = rig
        .until(id, "asked", |screen| {
            screen["status"] == "needsInput" && text(screen).contains("run one")
        })
        .await;
    typed(rig.key(id, &asks, "1").await);
    wait("answered", || rig.logged("yes one") == 1).await;
    rig.until(id, "finished", |screen| screen["status"] == "finishedUnseen").await;
    typed(rig.send(id, "long").await);
    rig.at(id, "working").await;
    let (status, reply) = rig.interrupt(id).await;
    assert_eq!((status, reply["stopped"].as_bool()), (200, Some(true)), "{reply}");
    let (status, _) = rig.say(id, "seen", &json!({ "turn": 1 })).await;
    assert_eq!(status, 200);
    typed(rig.send(id, "become-a-shell").await);
    rig.until(id, "a shell", |screen| screen["inputRefused"] == "shell_input_off").await;
    rig.nothing_can_be_typed(id, 403, "shell_input_off").await;

    // Out of reach, it says so.
    std::fs::write(&far.link, "exit 1\n").unwrap();
    far.core.stop();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (status, reply) = rig.send(id, "anyone?").await;
        if (status, kind(&reply)) == (503, "host_unreachable") {
            break;
        }
        assert!(Instant::now() < deadline, "{status} {reply}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A message that waits on another machine for a draft there is withdrawn
/// there if the agent turns into a shell meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_waiting_on_a_host_is_not_typed_into_what_became_a_shell() {
    if skipped_for_old_hc(WITHDRAWS) {
        return;
    }
    let Some(rig) = Rig::start().await else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let far = Far::start(&rig).await;
    let id = "far-agent-2";
    far.launch(&rig, id).await;
    let draft = far.typist(&rig, id);
    typed(rig.send(id, "soon-a-shell").await);
    draft.write(b"half a thought");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let pwned = far.root.path().join("pwned");
    let (status, reply) = rig.send(id, &format!("touch {}", pwned.display())).await;
    assert_eq!((status, kind(&reply)), (409, "delivery_unknown"), "{reply}");
    let message = reply["error"]["message"].as_str().unwrap();
    assert!(message.contains("withdrawn. It may or may not have been typed"), "{message}");
    // With the draft out of the way, nothing is left to be typed.
    draft.write(b"\x15\r");
    tokio::time::sleep(Duration::from_secs(2)).await;
    let after = rig.screen(id).await;
    assert_eq!(after["inputRefused"], "shell_input_off");
    assert!(!text(&after).contains("pwned"), "{after:#}");
    assert!(!pwned.exists());
}

/// So is one whose phone is removed meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_waiting_on_a_host_goes_with_its_phone() {
    if skipped_for_old_hc(WITHDRAWS) {
        return;
    }
    let Some(rig) = Rig::start().await else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let far = Far::start(&rig).await;
    let id = "far-agent-3";
    far.launch(&rig, id).await;
    let draft = far.typist(&rig, id);
    draft.write(b"half a thought");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let body = rig.body(json!({ "text": "from a removed phone" }));
    let path = format!("/v1/agents/{id}/send");
    // Its connection may be closed before there is an answer.
    let asked = rig.daemon.try_say(&path, &rig.token, body);
    let remove = async {
        // It is waiting by then.
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(rig.daemon.files.remove_phone(&rig.phone.id).unwrap());
    };
    let (answer, ()) = tokio::join!(asked, remove);
    assert!(answer.is_none_or(|(status, _)| status != 200));
    tokio::time::sleep(Duration::from_secs(2)).await;
    draft.write(b"\x15\r");
    wait("the draft to be cleared", || rig.logged("line ") == 1).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(rig.log(), ["line "]);
}

/// And one on a machine that cannot be told any more: it withdraws the
/// message by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_waiting_on_a_host_goes_with_the_connection() {
    if skipped_for_old_hc(WITHDRAWS) {
        return;
    }
    let Some(rig) = Rig::start().await else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    let far = Far::start(&rig).await;
    let id = "far-agent-4";
    far.launch(&rig, id).await;
    let draft = far.typist(&rig, id);
    draft.write(b"half a thought");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let lose = async {
        tokio::time::sleep(Duration::from_secs(2)).await;
        std::fs::write(&far.link, "exit 1\n").unwrap();
        rig.scratch.client.remove_machine("far").unwrap();
    };
    let ((status, reply), ()) = tokio::join!(rig.send(id, "from nowhere"), lose);
    assert_eq!((status, kind(&reply)), (409, "delivery_unknown"), "{reply}");
    // It waits ten seconds to hear from here.
    tokio::time::sleep(Duration::from_secs(12)).await;
    draft.write(b"\x15\r");
    wait("the draft to be cleared", || rig.logged("line ") == 1).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(rig.log(), ["line "]);
}

/// A machine whose herdr-core would type a message after it was withdrawn is
/// sent none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_message_is_left_on_a_host_that_would_not_withdraw_it() {
    let Some(rig) = Rig::start().await else {
        eprintln!("skipped: hc is not installed");
        return;
    };
    // What runs there finds an `hc` that says so of the core.
    let far = Far::start_with(&rig, |root| {
        use std::os::unix::fs::PermissionsExt as _;

        let hc = find_hc(&std::env::var("PATH").unwrap_or_default()).unwrap();
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = format!(
            r#"#!/usr/bin/env python3
import json, subprocess, sys
core = subprocess.Popen(["{}"] + sys.argv[1:], stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0)
for line in sys.stdin.buffer:
    core.stdin.write(line)
    answer = json.loads(core.stdout.readline())
    if "version" in answer.get("result", {{}}):
        answer["result"]["version"] = "0.1.19"
    print(json.dumps(answer), flush=True)
"#,
            hc.display()
        );
        std::fs::write(bin.join("hc"), script).unwrap();
        std::fs::set_permissions(bin.join("hc"), std::fs::Permissions::from_mode(0o755)).unwrap();
        Some(bin)
    })
    .await;
    let id = "far-agent-5";
    far.launch(&rig, id).await;
    // Nor when shells may be typed into: a removed phone's is withdrawn too.
    for shells in [false, true] {
        rig.daemon.allow_shells(shells);
        let (status, reply) = rig.send(id, "touch pwned").await;
        assert_eq!((status, kind(&reply)), (409, "herdr_core_too_old"), "{reply}");
        let message = reply["error"]["message"].as_str().unwrap();
        let command = format!("HC_SESSION={} hc machine update far`", rig.scratch._core.session());
        assert!(message.contains("0.1.20 or later on far,"), "{message}");
        assert!(message.contains(&command), "{message}");
    }
    // Longer than a message waits for nobody to be typing.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(rig.log().is_empty(), "{:?}", rig.log());
}

/// Write the fixtures with what changes from run to run made fixed.
fn record(rig: &Rig, ids: &[String], fixtures: BTreeMap<&str, Value>) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("schema").join("fixtures");
    for (name, mut fixture) in fixtures {
        for (field, fixed) in [
            (
                "screen",
                "5e1f0c9a3b7d.0.9f2c44d1a07be3586c1f90ab.1.5b0e7a31c2d94f86e7150c3a.77d1f3a2b9c04e58a6d1f2c3",
            ),
            ("version", "c41d7e09b2f5a8360d9e1b74"),
            ("requestId", "6f9619ff-8b86-4d01-b42d-00cf4fc964ff"),
        ] {
            if fixture[field].is_string() {
                fixture[field] = fixed.into();
            }
        }
        let mut text = serde_json::to_string_pretty(&fixture).unwrap();
        text = text.replace(&rig.epoch, "5e1f0c9a3b7d");
        for id in ids {
            text = text.replace(id.as_str(), "0b6f1d2e-8c4a-4f3b-9e7d-5a2c1b0e9f84");
        }
        text.push('\n');
        std::fs::write(dir.join(format!("{name}.json")), text).unwrap();
    }
}
