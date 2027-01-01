//! Notifications on the user's phones (docs/companion-api.md,
//! "Notifications").
//!
//! `decide` says which agents deserve one, by the desktop's own rules.
//! `post` holds, gathers and takes back. `seal` writes the text and seals
//! it. `deliver` is what carries it: `cloudkit` in a build signed for it.
//! This file ties them together on two threads: one looks at the agents
//! whenever something changed, and the other makes the calls, so that
//! nothing else in the daemon ever waits for iCloud.

pub mod decide;
pub mod deliver;
pub mod post;
pub mod presence;
pub mod seal;
pub mod store;

#[cfg(target_os = "macos")]
pub mod cloudkit;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use tempest_core::companion::Files;
use tempest_core::companion::store::{Stamp, stamp};
use tempest_core::config::{AppConfig, NotificationsConfig, Paths, ResolvedNotificationsConfig};

use crate::api::{
    NotificationKey, NotificationLog, Notifications, NotificationsRequest,
    NotificationsUnavailable, QuietHours,
};
use crate::hub::{Hub, now_ms};
use decide::{Decider, Now};
use deliver::{Deliver, Parcel, Trouble};
use post::{About, Call, Post};
use store::{Book, Chosen, Store};

/// How often things are looked at while something waits: for the user to
/// come back to the Mac, say, which nothing announces.
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// And while nothing does.
const LOOK_SELDOM: Duration = Duration::from_secs(5);
/// The first wait after a call failed, and the longest.
const RETRY_FIRST: u64 = 2_000;
const RETRY_LAST: u64 = 5 * 60 * 1000;
/// How often iCloud is asked whether all is well when nothing is wrong:
/// the account may have been changed.
const CHECK_EVERY: u64 = 60 * 60 * 1000;
/// A phone that asks gets an answer no older than this, if iCloud gives one
/// in time.
const CHECK_FOR_A_PHONE: u64 = 10_000;
/// How long a phone waits for a newer one.
const ANSWER_WITHIN: Duration = Duration::from_secs(3);

/// How delivery is doing.
#[derive(Default)]
struct Health {
    /// Why nothing can be sent now.
    trouble: Option<Trouble>,
    /// The last notification was refused, though iCloud can be reached.
    refusal: Option<Trouble>,
    /// Whether it was ever looked at.
    known: bool,
    checked_at: u64,
    next_check: u64,
    /// Until when iCloud asked to be left alone, whoever wants to know.
    not_before: u64,
    /// How many calls failed in a row.
    failures: u32,
    /// The zones are made, in this run.
    prepared: bool,
}

/// Why something a phone asked for was not done.
#[derive(Debug)]
pub enum Refused {
    /// It makes no sense.
    Wrong(String),
    /// This Mac could not do it.
    Failed(String),
}

impl Health {
    /// Whether a phone that asks at `now` is to have a newer answer.
    fn is_stale(&self, now: u64) -> bool {
        !self.known || (now >= self.checked_at + CHECK_FOR_A_PHONE && now >= self.not_before)
    }

    fn failed(&mut self, trouble: Trouble, now: u64) {
        let doubled = RETRY_FIRST.saturating_mul(1 << self.failures.min(10)).min(RETRY_LAST);
        let asked = trouble.again_in.map_or(0, |wait| wait.as_millis() as u64);
        self.failures += 1;
        self.next_check = now + doubled.max(asked);
        self.not_before = now + asked;
        self.trouble = Some(trouble);
        self.known = true;
        // So that the next check goes all the way to iCloud.
        self.prepared = false;
    }
}

struct State {
    chosen: Chosen,
    /// There while notifications are on.
    decider: Option<Decider>,
    post: Post,
    health: Health,
    /// A phone wants to know how delivery is doing.
    asked: bool,
    /// Whether what waits to be written was held against the agents, the
    /// settings and the clock since any of them was lost sight of or
    /// changed.
    current: bool,
    /// The last listing of the agents that was looked at.
    listing: u64,
    /// What is on disk.
    saved: Book,
    /// It could not be written last time.
    unsaved: bool,
}

impl State {
    fn book(&self) -> Book {
        let post = self.post.book();
        Book {
            told: self.decider.as_ref().map(|decider| decider.told().clone()),
            notices: post.notices.clone(),
            log: post.log.clone(),
        }
    }

    fn settle(&mut self, all: Vec<About>) {
        if let Some(decider) = &mut self.decider {
            for about in all {
                decider.settle(&about.agent, &about.key);
            }
        }
    }
}

/// What was last read of files that seldom change.
#[derive(Default)]
struct Read {
    phones: Option<Stamp>,
    config: Option<(Option<Stamp>, Vec<String>)>,
}

/// When the Mac was last used, if it is not locked.
pub type UsedAt = Box<dyn Fn() -> Option<u64> + Send + Sync>;

pub struct Notifier {
    hub: Arc<Hub>,
    paths: Paths,
    /// `None` in a build that cannot send any.
    deliver: Option<Arc<dyn Deliver>>,
    used_at: UsedAt,
    /// Never held across a call to iCloud.
    state: Mutex<State>,
    /// Something for the delivering thread, or news of it.
    changed: Condvar,
    /// The key and the files. Taken after `state` where both are.
    store: Mutex<Store>,
    read: Mutex<Read>,
    stopped: AtomicBool,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Notifier {
    /// Reads what an earlier run kept. Nothing happens until
    /// [`Notifier::start`].
    pub fn new(
        hub: Arc<Hub>,
        paths: Paths,
        deliver: Option<Arc<dyn Deliver>>,
        used_at: UsedAt,
    ) -> Arc<Notifier> {
        let store = Store::new(Files::of(&paths));
        let (chosen, saved) = (store.chosen(), store.book());
        let now = now_ms();
        let mut post = Post::new(saved.post(), now);
        let decider = chosen.on.then(|| Decider::new(saved.told.clone()));
        if !chosen.on {
            post.clear(now);
        }
        let health = Health::default();
        let state = State {
            chosen,
            decider,
            post,
            health,
            asked: false,
            current: false,
            listing: 0,
            saved,
            unsaved: false,
        };
        Arc::new(Notifier {
            hub,
            paths,
            deliver,
            used_at,
            state: Mutex::new(state),
            changed: Condvar::new(),
            store: Mutex::new(store),
            read: Mutex::default(),
            stopped: AtomicBool::new(false),
            threads: Mutex::default(),
        })
    }

    /// Start its two threads.
    pub fn start(self: &Arc<Self>) -> std::io::Result<()> {
        let Some(deliver) = self.deliver.clone() else {
            return Ok(());
        };
        let notifier = self.clone();
        let looking =
            std::thread::Builder::new().name("companion-notify".into()).spawn(move || {
                let mut last = 0;
                while !notifier.stopped.load(Ordering::Relaxed) {
                    let within = notifier.look();
                    last = notifier.hub.wait_until_stirred(last, within);
                }
            })?;
        let notifier = self.clone();
        self.threads.lock().push(looking);
        let delivering =
            std::thread::Builder::new().name("companion-deliver".into()).spawn(move || {
                while !notifier.stopped.load(Ordering::Relaxed) {
                    notifier.deliver_next(&*deliver);
                }
            })?;
        self.threads.lock().push(delivering);
        Ok(())
    }

    /// End the threads, for tests, and wait for what they are at.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.hub.stir();
        self.changed.notify_all();
        for thread in std::mem::take(&mut *self.threads.lock()) {
            let _ = thread.join();
        }
    }

    /// Never says what a notification is about.
    fn log(&self, line: &str) {
        let _ = self.store.lock().files().log_line(line);
    }

    /// Save what is to be remembered, if it changed.
    fn save(&self, state: &mut State) {
        let book = state.book();
        if book == state.saved {
            return;
        }
        // Let go of the store first: the log is written through it too.
        let result = self.store.lock().save_book(&book);
        match result {
            Ok(()) => (state.saved, state.unsaved) = (book, false),
            Err(error) => {
                // Once, and not every second until there is room again.
                if !std::mem::replace(&mut state.unsaved, true) {
                    self.log(&format!("cannot write notices.json: {error}"));
                }
            }
        }
    }

    /// The worktrees muted in Tempest.
    fn muted(&self) -> Vec<String> {
        let now = stamp(&self.paths.config_file());
        let mut read = self.read.lock();
        match &read.config {
            Some((was, muted)) if *was == now => muted.clone(),
            _ => {
                let config = AppConfig::load(&self.paths);
                let muted = NotificationsConfig::resolve(config.notifications.as_ref())
                    .muted_worktree_paths;
                read.config = Some((now, muted.clone()));
                muted
            }
        }
    }

    /// Notice phones that were removed: the key changes, and with the last
    /// of them notifications end.
    fn follow_phones(&self) {
        let now = stamp(&self.store.lock().files().phones());
        if std::mem::replace(&mut self.read.lock().phones, now) == now && now.is_some() {
            return;
        }
        let store = self.store.lock();
        // Makes another key if it has to.
        let _ = store.key_id();
        let nobody = store.nobody_is_paired();
        drop(store);
        if nobody && self.state.lock().chosen.on {
            let off = NotificationsRequest { on: Some(false), ..Default::default() };
            if self.change(&off).is_ok() {
                self.log("notifications are off: no phone is paired any more");
            }
        }
    }

    /// Look at the agents, and say how soon to look again.
    fn look(&self) -> Duration {
        self.follow_phones();
        if !self.state.lock().chosen.on {
            return LOOK_SELDOM;
        }
        let Some((listing, agents)) = self.hub.watched() else {
            let mut state = self.state.lock();
            state.current = false;
            if let Some(decider) = &mut state.decider {
                decider.lost_sight();
            }
            return LOOK_EVERY;
        };
        let (open, used_at, muted) = (self.hub.open_on_a_phone(), (self.used_at)(), self.muted());
        let mut state = self.state.lock();
        let now = now_ms();
        let config = rules(&state.chosen, muted);
        let quiet = is_quiet(&state.chosen.quiet_hours, now);
        let exited = state.chosen.exited;
        let State { decider: Some(decider), post, health, listing: last, .. } = &mut *state else {
            return LOOK_SELDOM;
        };
        // Listed anew: what they did meanwhile, nobody saw.
        if std::mem::replace(last, listing) != listing {
            decider.lost_sight();
        }
        let facts = Now { ms: now, agents: &agents, open: &open, used_at, config: &config, exited };
        for item in decider.look(&facts) {
            post.add(item);
        }
        let stuck = health.trouble.is_some();
        let over = post.step(
            now,
            quiet,
            stuck,
            |about| decider.still_waits(&about.agent, &about.key),
            |news| agents.get(&news.agent).is_some_and(|agent| facts.wants(news.kind, agent)),
        );
        for (about, ready) in post.unsent() {
            decider.waits_to_go(&about.agent, &about.key, ready);
        }
        let due = [decider.next_due(), post.next_due()].into_iter().flatten().min();
        let (calls, idle) = (post.has_calls(), post.is_empty());
        state.settle(over);
        state.current = true;
        self.save(&mut state);
        drop(state);
        if calls {
            self.changed.notify_all();
        }
        let within = if idle && due.is_none() { LOOK_SELDOM } else { LOOK_EVERY };
        due.map_or(within, |due| within.min(Duration::from_millis(due.saturating_sub(now).max(10))))
    }

    /// Whether something may be written now. What waits is gone through
    /// by [`Notifier::look`], on the other thread, which may not have got
    /// to it: after a sleep, say.
    fn may_write(&self, state: &State, now: u64) -> bool {
        state.current && self.hub.is_connected() && !is_quiet(&state.chosen.quiet_hours, now)
    }

    /// Wait for something to do, and do it: one call to iCloud, or one
    /// look at whether it can be reached.
    fn deliver_next(&self, deliver: &dyn Deliver) {
        let mut state = self.state.lock();
        let now = now_ms();
        if state.post.expire(now) {
            self.save(&mut state);
        }
        let health = &state.health;
        let wanted = state.chosen.on || state.post.has_calls();
        let next_check = health.next_check.max(health.not_before);
        let due = wanted && now >= next_check;
        if due || (state.asked && health.is_stale(now)) {
            state.asked = false;
            let marker = state.chosen.on.then(|| state.chosen.marker.clone()).flatten();
            drop(state);
            return self.check(deliver, marker);
        }
        state.asked = false;
        if state.health.known
            && state.health.trouble.is_none()
            && state.post.has_calls()
            && let may_write = self.may_write(&state, now)
            && let Some(call) = state.post.next_call(now, may_write)
        {
            // On disk before the call: it may be in the database from
            // here on.
            self.save(&mut state);
            drop(state);
            return self.make(deliver, &call);
        }
        // By the clock on the wall, which goes on while the Mac sleeps.
        let until = next_check.saturating_sub(now).clamp(50, 1000);
        self.changed.wait_for(&mut state, Duration::from_millis(until));
    }

    fn check(&self, deliver: &dyn Deliver, marker: Option<String>) {
        let result = deliver.check();
        let prepares = marker.is_some();
        let result = match (result, marker) {
            (Ok(()), Some(marker)) => deliver.prepare(&marker),
            (result, _) => result,
        };
        let mut state = self.state.lock();
        let now = now_ms();
        let was = state.health.trouble.as_ref().map(|trouble| trouble.why);
        let first = !state.health.known;
        state.health.checked_at = now;
        let is = match result {
            Ok(()) => {
                let idle = !state.post.has_calls();
                // Turned on since this began: the zones are still to be made.
                let more = state.chosen.on && !prepares;
                let health = &mut state.health;
                (health.trouble, health.known) = (None, true);
                health.prepared = prepares;
                health.next_check = if more { now } else { now + CHECK_EVERY };
                if idle {
                    health.failures = 0;
                }
                None
            }
            Err(trouble) => {
                let said = (trouble.why, trouble.message.clone());
                state.health.failed(trouble, now);
                Some(said)
            }
        };
        drop(state);
        self.changed.notify_all();
        match is {
            Some((why, message)) if was != Some(why) => {
                self.log(&format!("notifications cannot be sent now ({why:?}): {message}"));
            }
            None if was.is_some() || first => self.log("notifications can be sent"),
            _ => {}
        }
    }

    fn make(&self, deliver: &dyn Deliver, call: &Call) {
        let result = match call {
            Call::TakeBack { id } => deliver.withdraw(id),
            Call::Write { id, thread, news, update } => {
                // Looked up for each: a phone may have been removed just now.
                let key = self.store.lock().key();
                match key {
                    Ok(key) => {
                        let notice = seal::notice(id, news, *update, now_ms());
                        deliver.send(&Parcel {
                            id: id.clone(),
                            thread: thread.clone(),
                            sealed: seal::seal(&notice, &key),
                        })
                    }
                    Err(error) => Err(Trouble::new(
                        NotificationsUnavailable::Unknown,
                        format!("The key cannot be kept: {error}"),
                    )),
                }
            }
        };
        let now = now_ms();
        let mut state = self.state.lock();
        let told = state.post.done(call, &result, now);
        state.settle(told);
        let what = match call {
            Call::Write { .. } => "written",
            Call::TakeBack { .. } => "withdrawn",
        };
        let line = match &result {
            Ok(()) => format!("notification {}: {what}", call.id()),
            Err(trouble) => format!(
                "notification {}: not {what} ({:?}): {}",
                call.id(),
                trouble.why,
                trouble.message
            ),
        };
        match result {
            Ok(()) => {
                state.health.failures = 0;
                if matches!(call, Call::Write { .. }) {
                    state.health.refusal = None;
                }
            }
            Err(trouble) if trouble.is_final() && matches!(call, Call::Write { .. }) => {
                state.health.refusal = Some(trouble);
            }
            Err(trouble) => state.health.failed(trouble, now),
        }
        self.save(&mut state);
        drop(state);
        self.log(&line);
        // What was gathered meanwhile may have waited for this.
        self.hub.stir();
    }

    /// `GET /v1/notifications`. Waits a moment for word from iCloud, so not
    /// for a thread that serves.
    pub fn settings(&self) -> Notifications {
        let mut state = self.state.lock();
        if self.deliver.is_some() {
            state.asked = true;
            self.changed.notify_all();
            let (asked, until) = (now_ms(), Instant::now() + ANSWER_WITHIN);
            while state.health.is_stale(asked)
                && !self.changed.wait_until(&mut state, until).timed_out()
            {}
        }
        let health = &state.health;
        let trouble = health.trouble.as_ref().or(health.refusal.as_ref());
        let (unavailable, message) = match (&self.deliver, trouble) {
            (None, _) => (
                Some(NotificationsUnavailable::NotInThisBuild),
                Some("This Tempest was not built with notifications for the phone".to_owned()),
            ),
            (_, Some(trouble)) => (Some(trouble.why), Some(trouble.message.clone())),
            (_, None) if !health.known => (Some(NotificationsUnavailable::Unknown), None),
            _ => (None, None),
        };
        let chosen = state.chosen.clone();
        let marker = chosen.marker.filter(|_| health.prepared);
        drop(state);
        Notifications {
            on: chosen.on,
            needs_input: chosen.needs_input,
            finished: chosen.finished,
            exited: chosen.exited,
            quiet_hours: chosen.quiet_hours,
            unavailable,
            message,
            key_id: self.store.lock().key_id(),
            marker,
        }
    }

    /// `POST /v1/notifications`.
    pub fn change(&self, request: &NotificationsRequest) -> Result<(), Refused> {
        if let Some(hours) = &request.quiet_hours {
            sound(hours).map_err(Refused::Wrong)?;
        }
        let mut state = self.state.lock();
        let mut chosen = state.chosen.clone();
        let was_on = chosen.on;
        chosen.on = request.on.unwrap_or(chosen.on);
        chosen.needs_input = request.needs_input.unwrap_or(chosen.needs_input);
        chosen.finished = request.finished.unwrap_or(chosen.finished);
        chosen.exited = request.exited.unwrap_or(chosen.exited);
        if let Some(hours) = &request.quiet_hours {
            chosen.quiet_hours = hours.clone();
        }
        if chosen.on {
            chosen.marker.get_or_insert_with(store::marker);
        }
        if chosen == state.chosen {
            return Ok(());
        }
        self.store
            .lock()
            .save_chosen(&chosen)
            .map_err(|error| Refused::Failed(format!("The settings cannot be kept: {error}")))?;
        state.chosen = chosen;
        state.current = false;
        let on = state.chosen.on;
        if on != was_on {
            // Whoever turns them on is looking at what waits already.
            state.decider = on.then(|| Decider::new(None));
            state.health.next_check = 0;
            state.health.refusal = None;
            if !on {
                state.post.clear(now_ms());
            }
            self.save(&mut state);
        }
        drop(state);
        if on != was_on {
            self.log(if on { "notifications turned on" } else { "notifications turned off" });
        }
        self.hub.stir();
        self.changed.notify_all();
        Ok(())
    }

    /// `GET /v1/notifications/key`, for a phone with a session.
    pub fn key(&self, phone: &str) -> Result<NotificationKey, Refused> {
        let key = self.store.lock().key_for(phone);
        key.map_err(|_| Refused::Failed("The key cannot be kept on this Mac".into()))
    }

    /// `GET /v1/notifications/log`.
    pub fn history(&self) -> NotificationLog {
        let state = self.state.lock();
        NotificationLog { notices: state.post.book().log.iter().rev().cloned().collect() }
    }

    /// For `tempest companion status`.
    pub fn status(&self) -> String {
        let state = self.state.lock();
        let on = if state.chosen.on { "on" } else { "off" };
        let health = &state.health;
        match (&self.deliver, health.trouble.as_ref().or(health.refusal.as_ref())) {
            (None, _) => format!("{on} (not in this build)"),
            (_, Some(trouble)) if state.chosen.on => format!("{on}, but {}", trouble.message),
            _ => on.to_owned(),
        }
    }
}

/// The desktop's rules with the phone's choices. The desktop's "silence"
/// is about the Mac's own banners and is not followed.
fn rules(chosen: &Chosen, muted_worktree_paths: Vec<String>) -> ResolvedNotificationsConfig {
    ResolvedNotificationsConfig {
        silenced: false,
        notify_on_needs_input: chosen.needs_input,
        notify_on_turn_finished: chosen.finished,
        play_sound: false,
        show_dock_badge: false,
        muted_worktree_paths,
        ..NotificationsConfig::resolve(None)
    }
}

/// `HH:MM` as minutes since midnight.
fn minutes(text: &str) -> Option<u32> {
    let (hours, minutes) = text.split_once(':')?;
    let number = |part: &str, below: u32| {
        let whole = part.len() == 2 && part.bytes().all(|byte| byte.is_ascii_digit());
        part.parse().ok().filter(|number: &u32| whole && *number < below)
    };
    Some(number(hours, 24)? * 60 + number(minutes, 60)?)
}

/// Whether these quiet hours can be followed, or why not.
fn sound(hours: &QuietHours) -> Result<(), String> {
    let (Some(start), Some(end)) = (minutes(&hours.start), minutes(&hours.end)) else {
        return Err("Quiet hours begin and end at a time such as 22:00".into());
    };
    if start == end {
        return Err("Quiet hours must not begin and end at the same time".into());
    }
    match &hours.time_zone {
        Some(name) if jiff::tz::TimeZone::get(name).is_err() => {
            Err("This Mac does not know that time zone".into())
        }
        _ => Ok(()),
    }
}

/// Whether `now` is in them, by the clock of the phone's time zone.
fn is_quiet(hours: &QuietHours, now: u64) -> bool {
    let (Some(start), Some(end)) = (minutes(&hours.start), minutes(&hours.end)) else {
        return false;
    };
    let Ok(at) = jiff::Timestamp::from_millisecond(now as i64) else {
        return false;
    };
    let named = hours.time_zone.as_deref().and_then(|name| jiff::tz::TimeZone::get(name).ok());
    let at = at.to_zoned_datetime(named.unwrap_or_else(jiff::tz::TimeZone::system));
    let at = at.hour() as u32 * 60 + at.minute() as u32;
    hours.on && if start < end { (start..end).contains(&at) } else { at >= start || at < end }
}

/// What carries notifications in this build, if anything does.
pub fn deliverer() -> Option<Arc<dyn Deliver>> {
    #[cfg(target_os = "macos")]
    {
        cloudkit::CloudKit::open().map(|cloud| Arc::new(cloud) as Arc<dyn Deliver>)
    }
    #[cfg(not(target_os = "macos"))]
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hours(start: &str, end: &str, zone: Option<&str>) -> QuietHours {
        QuietHours {
            on: true,
            start: start.into(),
            end: end.into(),
            time_zone: zone.map(str::to_owned),
        }
    }

    #[test]
    fn quiet_hours_go_by_the_phones_clock_and_may_pass_midnight() {
        // 2027-01-01 12:00 UTC: 21:00 in Tokyo, 13:00 in Amsterdam.
        let noon = 1_798_804_800_000;
        let hour = 60 * 60 * 1000;
        let night = hours("22:00", "07:00", Some("Asia/Tokyo"));
        assert!(!is_quiet(&night, noon));
        assert!(is_quiet(&night, noon + hour), "22:00 itself");
        assert!(is_quiet(&night, noon + 9 * hour), "06:00");
        assert!(!is_quiet(&night, noon + 10 * hour), "07:00 itself");
        let lunch = hours("12:30", "13:30", Some("Europe/Amsterdam"));
        assert!(is_quiet(&lunch, noon) && !is_quiet(&lunch, noon + hour));
        assert!(!is_quiet(&QuietHours { on: false, ..lunch }, noon));
        // In July Amsterdam is another hour ahead.
        let july = 1_814_356_800_000;
        assert!(!is_quiet(&hours("12:30", "13:30", Some("Europe/Amsterdam")), july));
    }

    #[test]
    fn quiet_hours_that_make_no_sense_are_refused() {
        assert!(sound(&hours("22:00", "07:00", None)).is_ok());
        for (start, end) in [
            ("24:00", "07:00"),
            ("7:00", "08:00"),
            ("", "08:00"),
            ("08:00", "08:00"),
            ("+1:00", "08:00"),
        ] {
            assert!(sound(&hours(start, end, None)).is_err(), "{start} to {end}");
        }
        assert!(sound(&hours("22:00", "07:00", Some("Mars/Olympus"))).is_err());
        assert!(sound(&hours("22:00", "07:00", Some("../../etc/passwd"))).is_err());
    }

    /// Stands in for iCloud.
    #[derive(Default)]
    struct Cloud {
        zones: Mutex<Vec<String>>,
        sent: Mutex<Vec<String>>,
        down: Mutex<Option<NotificationsUnavailable>>,
        /// How long it asks to be left alone then, and how often it was asked.
        again_in: Mutex<Option<Duration>>,
        checks: Mutex<usize>,
        /// What happens while it looks at the account.
        meanwhile: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl Deliver for Cloud {
        fn check(&self) -> Result<(), Trouble> {
            if let Some(meanwhile) = self.meanwhile.lock().take() {
                meanwhile();
            }
            *self.checks.lock() += 1;
            let again_in = *self.again_in.lock();
            self.down
                .lock()
                .map_or(Ok(()), |why| Err(Trouble { again_in, ..Trouble::new(why, "down") }))
        }

        fn prepare(&self, marker: &str) -> Result<(), Trouble> {
            self.zones.lock().push(marker.to_owned());
            Ok(())
        }

        fn send(&self, parcel: &Parcel) -> Result<(), Trouble> {
            self.sent.lock().push(parcel.id.clone());
            Ok(())
        }

        fn withdraw(&self, _: &str) -> Result<(), Trouble> {
            Ok(())
        }
    }

    /// One whose threads are not started, with a phone that is paired.
    fn notifier() -> (tempfile::TempDir, Arc<Cloud>, Arc<Notifier>) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let files = Files::of(&paths);
        files.ensure_dir().unwrap();
        let phone = tempest_core::companion::store::Phone {
            id: "p".into(),
            name: "Phone".into(),
            public_key: String::new(),
            paired_at: 0,
        };
        files.update_phones(|all| all.push(phone)).unwrap();
        let cloud = Arc::new(Cloud::default());
        let notifier = Notifier::new(Hub::new(), paths, Some(cloud.clone()), Box::new(|| None));
        (dir, cloud, notifier)
    }

    fn on() -> NotificationsRequest {
        NotificationsRequest { on: Some(true), ..Default::default() }
    }

    /// Something that waits to be written.
    fn queue(state: &mut State) {
        state.post.add(decide::News {
            agent: "a".into(),
            key: "k".into(),
            kind: crate::api::NoticeKind::NeedsInput,
            at: 0,
            title: "one".into(),
            body: "two".into(),
            worktree_id: None,
            ready: None,
        });
        state.post.step(now_ms(), false, false, |_| true, |_| true);
    }

    #[test]
    fn a_full_disk_is_logged_once_and_stops_nothing() {
        let (_dir, _, notifier) = notifier();
        let file = Files::of(&notifier.paths).dir().join("notices.json");
        std::fs::create_dir(&file).unwrap();
        let mut state = notifier.state.lock();
        queue(&mut state);
        notifier.save(&mut state);
        notifier.save(&mut state);
        let log = || {
            let log = Files::of(&notifier.paths).dir().join("companion.log");
            std::fs::read_to_string(log).unwrap().matches("cannot write notices.json").count()
        };
        assert_eq!(log(), 1);
        std::fs::remove_dir(&file).unwrap();
        notifier.save(&mut state);
        assert!(file.is_file() && state.saved == state.book());
    }

    #[test]
    fn nothing_is_written_out_of_sight_in_quiet_hours_or_before_it_was_gone_through() {
        let (_dir, cloud, notifier) = notifier();
        notifier.change(&on()).unwrap();
        notifier.deliver_next(&*cloud);
        queue(&mut notifier.state.lock());
        let quiet = |on| {
            let clock = |minutes: u64| {
                let at = (now_ms() / 60_000 + minutes) % 1440;
                format!("{:02}:{:02}", at / 60, at % 60)
            };
            QuietHours { on, ..hours(&clock(1380), &clock(60), Some("UTC")) }
        };
        for (connected, current, is_quiet) in
            [(false, true, false), (true, false, false), (true, true, true), (true, true, false)]
        {
            if connected {
                notifier.hub.replace_terminals(Vec::new());
            }
            let mut state = notifier.state.lock();
            state.current = current;
            state.chosen.quiet_hours = quiet(is_quiet);
            drop(state);
            notifier.deliver_next(&*cloud);
            let may = connected && current && !is_quiet;
            assert_eq!(cloud.sent.lock().len(), usize::from(may), "{connected} {current}");
        }
        // Another choice is held against what waits first.
        let less = NotificationsRequest { finished: Some(false), ..Default::default() };
        notifier.change(&less).unwrap();
        assert!(!notifier.state.lock().current);
    }

    #[test]
    fn turning_them_on_during_a_check_still_makes_the_marker() {
        let (_dir, cloud, notifier) = notifier();
        let turns_on = notifier.clone();
        *cloud.meanwhile.lock() = Some(Box::new(move || turns_on.change(&on()).unwrap()));
        notifier.state.lock().asked = true;
        notifier.deliver_next(&*cloud);
        assert!(cloud.zones.lock().is_empty(), "they were off when it began");
        notifier.deliver_next(&*cloud);
        let marker = notifier.settings().marker.expect("the phone is told of it");
        assert_eq!(*cloud.zones.lock(), [marker]);
    }

    #[test]
    fn a_phone_that_asks_is_not_told_of_trouble_that_is_over() {
        let (_dir, cloud, notifier) = notifier();
        *cloud.down.lock() = Some(NotificationsUnavailable::NoAccount);
        notifier.start().unwrap();
        assert_eq!(notifier.settings().unavailable, Some(NotificationsUnavailable::NoAccount));
        *cloud.down.lock() = None;
        let hour = 60 * 60 * 1000;
        let mut state = notifier.state.lock();
        (state.health.checked_at, state.health.next_check) = (now_ms() - hour, now_ms() + hour);
        drop(state);
        assert_eq!(notifier.settings().unavailable, None);
        notifier.stop();
    }

    #[test]
    fn a_wait_icloud_asks_for_is_kept_whoever_asks() {
        let (_dir, cloud, notifier) = notifier();
        *cloud.down.lock() = Some(NotificationsUnavailable::Unreachable);
        *cloud.again_in.lock() = Some(Duration::from_secs(300));
        notifier.start().unwrap();
        let why = |notifier: &Notifier| notifier.settings().unavailable;
        assert_eq!(why(&notifier), Some(NotificationsUnavailable::Unreachable));
        *cloud.down.lock() = None;
        notifier.state.lock().health.checked_at = 0;
        let asked = Instant::now();
        notifier.change(&on()).unwrap();
        assert_eq!(why(&notifier), Some(NotificationsUnavailable::Unreachable));
        assert!(asked.elapsed() < Duration::from_secs(1), "and nobody waits for it");
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(*cloud.checks.lock(), 1);
        // It is over.
        notifier.state.lock().health.not_before = 0;
        assert_eq!(why(&notifier), None);
        notifier.stop();
    }
}
