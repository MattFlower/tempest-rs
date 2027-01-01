//! Notifications (docs/companion-api.md, "Notifications") from a real
//! agent's prompt to what would reach iCloud, against a scratch
//! herdr-core, with a stand-in for iCloud: what is written is sealed, a
//! paired phone opens it, and it is gone once the agent is dealt with.
//! Skipped when `hc` is not installed.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{AGENT, Daemon, Desktop, Phone, Scratch, kind};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tempest_companion::api::{Notice, NoticeKind, NotificationsUnavailable};
use tempest_companion::auth::Limits;
use tempest_companion::hub::{self, CoreAddress, Hub, now_ms};
use tempest_companion::notify::Notifier;
use tempest_companion::notify::deliver::{Deliver, Parcel, Trouble};
use tempest_companion::notify::seal;
use tempest_companion::{start, stream};
use tempest_control::types::{AgentKind, LaunchAgentParams};
use tempest_core::companion::Files;
use tempest_core::companion::store::base64_decode;
use tempest_core::config::Paths;
use tempest_hc::labels;

/// iCloud, as far as the daemon can tell.
#[derive(Default)]
struct Cloud {
    /// Everything ever written, and what is there now.
    written: Mutex<Vec<Parcel>>,
    there: Mutex<Vec<String>>,
    zones: Mutex<Vec<String>>,
    /// Why it does not work, if it does not.
    down: Mutex<Option<NotificationsUnavailable>>,
    /// How long each call takes.
    slow: Mutex<Duration>,
}

impl Cloud {
    fn answer(&self) -> Result<(), Trouble> {
        std::thread::sleep(*self.slow.lock());
        match *self.down.lock() {
            Some(why) => Err(Trouble::new(why, "The stand-in is down")),
            None => Ok(()),
        }
    }

    fn count(&self) -> (usize, usize) {
        (self.written.lock().len(), self.there.lock().len())
    }

    fn last(&self) -> Parcel {
        self.written.lock().last().expect("something was written").clone()
    }
}

impl Deliver for Cloud {
    fn check(&self) -> Result<(), Trouble> {
        self.answer()
    }

    fn prepare(&self, marker: &str) -> Result<(), Trouble> {
        self.answer()?;
        self.zones.lock().push(marker.to_owned());
        Ok(())
    }

    fn send(&self, parcel: &Parcel) -> Result<(), Trouble> {
        self.answer()?;
        self.written.lock().push(parcel.clone());
        self.there.lock().push(parcel.id.clone());
        Ok(())
    }

    fn withdraw(&self, id: &str) -> Result<(), Trouble> {
        self.answer()?;
        self.there.lock().retain(|there| there != id);
        Ok(())
    }
}

struct Rig {
    daemon: Daemon,
    phone: Phone,
    token: String,
    cloud: Arc<Cloud>,
    /// When the Mac was last used.
    used_at: Arc<Mutex<Option<u64>>>,
    scratch: Scratch,
}

/// A daemon that tells `cloud`.
fn daemon(scratch: &Scratch, cloud: &Arc<Cloud>, used_at: &Arc<Mutex<Option<u64>>>) -> Daemon {
    let hub = Hub::new();
    let core = CoreAddress { socket: scratch.socket.clone() };
    hub::follow_core(hub.clone(), core.clone());
    hub::follow_worktrees(hub.clone(), scratch.paths(), Duration::from_millis(100));
    let (cloud, used_at) = (cloud.clone(), used_at.clone());
    let notifier = move |hub: Arc<Hub>, paths: Paths| {
        let notifier = Notifier::new(hub, paths, Some(cloud), Box::new(move || *used_at.lock()));
        notifier.start().unwrap();
        notifier
    };
    Daemon::telling(
        Files::of(&scratch.paths()),
        hub,
        core,
        Limits { approval: Duration::from_secs(10), ..Limits::default() },
        Duration::from_secs(15),
        stream::Limits::default(),
        start::WAIT,
        notifier,
    )
}

impl Rig {
    async fn start() -> Option<Rig> {
        let Some(scratch) = Scratch::start(AGENT) else {
            eprintln!("skipped: hc is not installed");
            return None;
        };
        let (cloud, used_at) = (Arc::new(Cloud::default()), Arc::default());
        let daemon = daemon(&scratch, &cloud, &used_at);
        let phone = Phone::new("Sam's iPhone");
        daemon.pair(&phone).await;
        let token = daemon.session(&phone).await.unwrap();
        until("the hub connects", || daemon.hub.is_connected()).await;
        Some(Rig { daemon, phone, token, cloud, used_at, scratch })
    }

    /// The daemon ends and starts again.
    async fn restart(self) -> Rig {
        self.daemon.notifier.stop();
        let daemon = daemon(&self.scratch, &self.cloud, &self.used_at);
        let token = daemon.session(&self.phone).await.unwrap();
        until("the hub connects", || daemon.hub.is_connected()).await;
        Rig { daemon, token, ..self }
    }

    async fn get(&self, what: &str) -> Value {
        let path = format!("/v1/notifications{what}");
        let (status, reply) = self.daemon.get(&path, Some(&self.token)).await;
        assert_eq!(status, 200, "{reply}");
        reply
    }

    async fn change(&self, change: Value) -> Value {
        let (status, reply) = self.daemon.say("/v1/notifications", &self.token, change).await;
        assert_eq!(status, 200, "{reply}");
        reply
    }

    /// What the phone makes of a parcel, with the key it gets now.
    async fn open(&self, parcel: &Parcel) -> Option<Notice> {
        let key = self.get("/key").await;
        let bytes = base64_decode(key["key"].as_str().unwrap()).unwrap();
        seal::open(&parcel.sealed, &parcel.id, &bytes.try_into().unwrap())
    }

    /// An agent at its prompt, and the tab it runs in.
    async fn launch(&self) -> (String, String, Desktop) {
        let mut control = self.scratch.control();
        let params = LaunchAgentParams { agent: Some(AgentKind::Claude), ..Default::default() };
        let launched =
            tokio::task::spawn_blocking(move || control.launch(params).unwrap()).await.unwrap();
        let address = self.scratch.address_of(&launched.id);
        let tab = Desktop::attach(&self.scratch.client, &address, 80, 24);
        until("the agent is ready", || tab.text().contains("ready")).await;
        (launched.id, address, tab)
    }

    fn files(&self) -> String {
        let read = |name: &str| {
            std::fs::read_to_string(self.daemon.files.dir().join(name)).unwrap_or_default()
        };
        read("companion.log") + &read("notices.json") + &read("notifications.json")
    }
}

#[track_caller]
fn until<'a>(what: &'a str, done: impl Fn() -> bool + 'a) -> impl Future<Output = ()> + 'a {
    let caller = std::panic::Location::caller();
    async move {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < deadline, "never: {what} (at {caller})");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

async fn ask(tab: &Desktop) {
    tab.attachment.write(b"ask\n");
    until("it asks", || tab.saw_lately("Do you want to run")).await;
}

async fn answer(tab: &Desktop) {
    tab.attachment.write(b"1");
    until("it was answered", || tab.saw_lately("did ask")).await;
}

/// What Tempest writes when an agent stops in the tab in front, once
/// herdr-core has counted the turn.
async fn on_screen(rig: &Rig, address: &str) {
    tokio::time::sleep(Duration::from_millis(200)).await;
    let client = &rig.scratch.client;
    let terminals = client.list_all(&Default::default()).unwrap();
    let terminal = terminals.iter().find(|terminal| terminal.address == address).unwrap();
    // How old something found in a listing is goes by this.
    assert!(terminal.status_ms.is_some_and(|at| at <= now_ms() && at + 60_000 > now_ms()));
    let seen = [(labels::SEEN.to_owned(), terminal.turn.to_string())];
    client.label(address, &seen.into()).unwrap();
}

/// Long enough for anything that is going to be sent to have been.
async fn a_while() {
    tokio::time::sleep(Duration::from_millis(2500)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_phone_is_told_of_a_prompt_until_it_is_answered() {
    let Some(rig) = Rig::start().await else { return };
    let (id, _, tab) = rig.launch().await;

    // Off until somebody turns them on, and then nothing is told of what
    // was waiting already.
    let settings = rig.get("").await;
    assert_eq!((&settings["on"], &settings["unavailable"]), (&json!(false), &Value::Null));
    assert_eq!((&settings["keyId"], &settings["marker"]), (&Value::Null, &Value::Null));
    tab.attachment.write(b"ask\n");
    until("it asks", || tab.saw_lately("Do you want to run")).await;
    a_while().await;
    rig.change(json!({ "on": true })).await;
    a_while().await;
    assert_eq!(rig.cloud.count(), (0, 0));
    let settings = rig.get("").await;
    let marker = settings["marker"].as_str().expect("iCloud answered").to_owned();
    assert!(rig.cloud.zones.lock().contains(&marker), "the phone can look for it");
    tab.attachment.write(b"1");
    until("it was answered", || tab.saw_lately("did ask")).await;

    // The next prompt is told, in words only a paired phone can read.
    let asked = Instant::now();
    tab.attachment.write(b"ask\n");
    until("it is written", || rig.cloud.count() == (1, 1)).await;
    assert!(asked.elapsed() < Duration::from_secs(3), "{:?}", asked.elapsed());
    let parcel = rig.cloud.last();
    let notice = rig.open(&parcel).await.expect("the phone's key opens it");
    assert_eq!(
        (notice.title.as_str(), notice.body.as_str()),
        ("default · Claude", "Waiting for your input")
    );
    assert_eq!(
        (notice.agents[0].id.as_str(), notice.agents[0].kind),
        (id.as_str(), NoticeKind::NeedsInput)
    );
    assert!(notice.id == parcel.id && !notice.update);
    assert_eq!(rig.get("").await["keyId"], rig.get("/key").await["keyId"]);

    // Answered, it is taken back.
    tab.attachment.write(b"1");
    until("it is gone", || rig.cloud.count() == (1, 0)).await;
    let log = rig.get("/log").await;
    let entry = &log["notices"][0];
    assert_eq!((&entry["id"], &entry["outcome"]), (&json!(parcel.id), &json!("withdrawn")));
    let time = |field: &str| entry[field].as_u64().unwrap();
    assert!(time("decidedAt") <= time("writtenAt") && time("writtenAt") <= time("withdrawnAt"));

    // Neither the key nor a word of it is in a file but the key's own, or
    // in what the phone is told of it.
    let key = rig.get("/key").await["key"].as_str().unwrap().to_owned();
    let (_, hello) = rig.daemon.get("/v1/hello", Some(&rig.token)).await;
    let told = format!("{}{}{}{hello}", rig.files(), rig.get("").await, log);
    assert!(rig.files().contains(&format!("notification {}: written", parcel.id)));
    for secret in [key.as_str(), "Waiting for your input", "default · Claude", &rig.scratch.repo()]
    {
        assert!(!told.contains(secret), "{secret} in {told}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_somebody_is_looking_at_is_not_told() {
    let Some(rig) = Rig::start().await else { return };
    let (id, address, tab) = rig.launch().await;
    rig.change(json!({ "on": true })).await;
    let (id, address, tab) = (id.as_str(), address.as_str(), &tab);
    // On screen, with somebody at the Mac.
    *rig.used_at.lock() = Some(now_ms());
    ask(tab).await;
    on_screen(&rig, address).await;
    a_while().await;
    assert_eq!(rig.cloud.count(), (0, 0));
    answer(tab).await;

    // On screen, and nobody has been there for a while. A new run does not
    // know who was there before.
    *rig.used_at.lock() = Some(now_ms() - 10 * 60 * 1000);
    let rig = rig.restart().await;
    ask(tab).await;
    on_screen(&rig, address).await;
    until("it is written", || rig.cloud.count() == (1, 1)).await;
    // Back at the Mac, where it is still in front.
    *rig.used_at.lock() = Some(now_ms());
    until("it is gone", || rig.cloud.count() == (1, 0)).await;
    *rig.used_at.lock() = None;
    answer(tab).await;

    // Open on a phone: its stream answers pings, as any WebSocket client's
    // does while the app runs.
    let mut watch = common::Watch::new(rig.daemon.stream(id, Some(&rig.token)).await.unwrap());
    watch.until("its screen", |watch| !watch.texts("screen", 0).is_empty()).await;
    tab.attachment.write(b"ask\n");
    let end = Instant::now() + Duration::from_secs(4);
    while Instant::now() < end {
        watch.read(Duration::from_millis(100)).await;
    }
    assert!(tab.saw_lately("Do you want to run"));
    assert_eq!(rig.cloud.count(), (1, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cloud_that_is_slow_or_gone_holds_up_nobody_and_loses_nothing() {
    let Some(rig) = Rig::start().await else { return };
    let (_, _, one) = rig.launch().await;
    let (_, _, two) = rig.launch().await;
    rig.change(json!({ "on": true })).await;
    until("it is ready", || !rig.cloud.zones.lock().is_empty()).await;

    // Gone, and slow about it.
    *rig.cloud.down.lock() = Some(NotificationsUnavailable::Unreachable);
    *rig.cloud.slow.lock() = Duration::from_secs(1);
    one.attachment.write(b"ask\n");
    two.attachment.write(b"ask\n");
    until("both ask", || one.saw_lately("Do you want") && two.saw_lately("Do you want")).await;
    a_while().await;
    for path in ["/v1/agents", "/v1/notifications", "/v1/notifications/log"] {
        let asked = Instant::now();
        assert_eq!(rig.daemon.get(path, Some(&rig.token)).await.0, 200);
        assert!(asked.elapsed() < Duration::from_millis(700), "{path}: {:?}", asked.elapsed());
    }
    let settings = rig.get("").await;
    assert_eq!(settings["unavailable"], "unreachable");
    assert_eq!(settings["message"], "The stand-in is down");

    // The daemon starts again meanwhile: what was not sent is not lost.
    let rig = rig.restart().await;
    a_while().await;
    assert_eq!(rig.cloud.count(), (0, 0));
    *rig.cloud.down.lock() = None;
    *rig.cloud.slow.lock() = Duration::ZERO;
    until("both are told", || {
        let there = rig.cloud.there.lock().clone();
        !there.is_empty()
            && rig
                .daemon
                .notifier
                .history()
                .notices
                .iter()
                .all(|notice| serde_json::to_value(notice.outcome).unwrap() != "waiting")
    })
    .await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let notice = rig.open(&rig.cloud.last()).await.unwrap();
    assert_eq!((notice.agents.len(), rig.cloud.there.lock().len()), (2, 1), "{notice:?}");

    // And again: it is not told twice, and still taken back.
    let (written, _) = rig.cloud.count();
    let rig = rig.restart().await;
    a_while().await;
    assert_eq!(rig.cloud.count(), (written, 1));
    one.attachment.write(b"1");
    two.attachment.write(b"1");
    until("it is gone", || rig.cloud.there.lock().is_empty()).await;
    assert_eq!(rig.cloud.count(), (written, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_phone_cannot_open_what_comes_after() {
    let Some(rig) = Rig::start().await else { return };
    let (_, _, tab) = rig.launch().await;
    rig.change(json!({ "on": true })).await;
    let lost = Phone::new("Lost");
    rig.daemon.pair(&lost).await;
    let token = rig.daemon.session(&lost).await.unwrap();
    let (_, old) = rig.daemon.get("/v1/notifications/key", Some(&token)).await;
    assert_eq!(rig.get("/key").await, old, "one key for all of them");

    rig.daemon.files.remove_phone(&lost.id).unwrap();
    let (status, refused) = rig.daemon.get("/v1/notifications/key", Some(&token)).await;
    assert_eq!((status, kind(&refused)), (401, "unauthorized"));
    tab.attachment.write(b"ask\n");
    until("it is written", || rig.cloud.count() == (1, 1)).await;
    let parcel = rig.cloud.last();
    let bytes = base64_decode(old["key"].as_str().unwrap()).unwrap();
    assert_eq!(seal::open(&parcel.sealed, &parcel.id, &bytes.try_into().unwrap()), None);
    assert!(rig.open(&parcel).await.is_some(), "the phone that is left fetches the new one");
    assert_ne!(rig.get("").await["keyId"], old["keyId"]);

    // With the last phone gone they are off, and nothing is left there.
    rig.daemon.files.remove_phone(&rig.phone.id).unwrap();
    until("it is gone", || rig.cloud.count() == (1, 0)).await;
    assert_eq!(rig.daemon.notifier.status(), "off");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_without_icloud_says_so_and_keeps_the_settings() {
    let daemon = Daemon::start(Limits::default());
    let phone = Phone::new("Sam's iPhone");
    daemon.pair(&phone).await;
    let token = daemon.session(&phone).await.unwrap();
    let (status, settings) = daemon.get("/v1/notifications", Some(&token)).await;
    assert_eq!((status, &settings["unavailable"]), (200, &json!("notInThisBuild")));
    assert!(settings["message"].is_string() && settings["marker"].is_null());

    let hours = json!({ "on": true, "start": "23:30", "end": "06:45", "timeZone": "Asia/Tokyo" });
    let change = json!({ "on": true, "exited": true, "quietHours": hours });
    let (status, settings) = daemon.say("/v1/notifications", &token, change).await;
    assert_eq!((status, &settings["quietHours"]), (200, &hours), "{settings}");
    // What is left out stays.
    let (_, settings) = daemon.say("/v1/notifications", &token, json!({ "finished": false })).await;
    let named = ["on", "needsInput", "finished", "exited"].map(|name| settings[name].clone());
    assert_eq!(json!(named), json!([true, true, false, true]));
    assert_eq!(settings["quietHours"], hours);

    for wrong in [
        json!({ "quietHours": { "on": true, "start": "25:00", "end": "06:45" } }),
        json!({ "quietHours": { "on": true, "start": "23:00", "end": "06:45", "timeZone": "Moon" } }),
        json!({ "on": "yes" }),
    ] {
        let (status, reply) = daemon.say("/v1/notifications", &token, wrong.clone()).await;
        assert_eq!((status, kind(&reply)), (400, "bad_request"), "{wrong}");
    }
    let (_, after) = daemon.get("/v1/notifications", Some(&token)).await;
    assert_eq!(after, settings, "nothing of it was taken");
}
