//! What becomes of news: held for quiet hours, gathered into one
//! notification, written, and taken back when it has been dealt with
//! (docs/companion-api.md, "Quiet hours", "A burst is one notification",
//! "Delivery"). Pure: the time comes in, and calls to make come out.

use serde::{Deserialize, Serialize};
use tempest_core::companion::store::{hex, random};

use super::decide::{News, matters_for};
use super::deliver::Trouble;
use crate::api::{LoggedNotice, NoticeOutcome};

/// What follows a notification within this long is gathered into one.
pub const GATHER_FOR: u64 = 10_000;
/// How long taking one back is tried.
const TAKE_BACK_FOR: u64 = 24 * 60 * 60 * 1000;
/// How many are remembered for the log.
const LOGGED: usize = 200;

/// A random name for a record or a thread.
fn name() -> String {
    hex(&random::<16>())
}

/// A wait of an agent's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct About {
    pub agent: String,
    pub key: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Item {
    news: News,
    /// Since when it could have been sent. Quiet hours do not count.
    ready: Option<u64>,
}

impl Item {
    fn about(&self) -> About {
        About { agent: self.news.agent.clone(), key: self.news.key.clone() }
    }

    /// Whether it has waited so long to be sent that it no longer matters.
    fn is_late(&self, now: u64) -> bool {
        self.ready.is_some_and(|ready| ready + matters_for(self.news.kind) <= now)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Stage {
    ToWrite,
    Written,
    ToTakeBack,
}

/// A notification that is somewhere between decided and gone. Its words
/// are kept in memory only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Kept {
    pub id: String,
    thread: String,
    about: Vec<About>,
    stage: Stage,
    /// Since when it is at this stage.
    since: u64,
    /// How many times writing it was begun. It may be in the database
    /// after the first.
    attempts: u32,
    #[serde(skip)]
    items: Vec<Item>,
    /// The one it takes the place of.
    #[serde(skip)]
    replaces: Option<String>,
}

/// What is kept across restarts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PostBook {
    pub notices: Vec<Kept>,
    /// Oldest first.
    pub log: Vec<LoggedNotice>,
}

/// A call to make.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Call {
    Write { id: String, thread: String, news: Vec<News>, update: bool },
    TakeBack { id: String },
}

impl Call {
    pub fn id(&self) -> &str {
        match self {
            Call::Write { id, .. } | Call::TakeBack { id } => id,
        }
    }
}

/// The time in which what follows a notification is gathered.
struct Window {
    until: u64,
    /// The notification it follows, which what is gathered would replace.
    first: String,
    /// What was gathered, once the time is over and `first` is still being
    /// written.
    gathered: Option<Vec<About>>,
}

#[derive(Default)]
pub struct Post {
    book: PostBook,
    held: Vec<Item>,
    quiet: bool,
    window: Option<Window>,
    /// What is being written just now.
    writing: Option<String>,
}

impl Post {
    /// Go on from what an earlier run kept. What it had not written is
    /// worked out anew by whoever decides, so here it is only taken back,
    /// if it may have got there.
    pub fn new(book: PostBook, now: u64) -> Post {
        let mut post = Post { book, ..Default::default() };
        let unwritten: Vec<String> = post.at(Stage::ToWrite).map(|kept| kept.id.clone()).collect();
        for id in unwritten {
            post.take_back(&id, NoticeOutcome::NotNeeded, now);
        }
        post
    }

    pub fn book(&self) -> &PostBook {
        &self.book
    }

    fn at(&self, stage: Stage) -> impl Iterator<Item = &Kept> {
        self.book.notices.iter().filter(move |kept| kept.stage == stage)
    }

    fn logged(&mut self, id: &str) -> Option<&mut LoggedNotice> {
        self.book.log.iter_mut().rev().find(|entry| entry.id == id)
    }

    /// Whether anything waits to be written or taken back.
    pub fn has_calls(&self) -> bool {
        self.book.notices.iter().any(|kept| kept.stage != Stage::Written)
    }

    /// Whether anything here may still change by what agents and people do.
    pub fn is_empty(&self) -> bool {
        self.held.is_empty() && self.book.notices.is_empty()
    }

    /// When to come back even if nothing happens.
    pub fn next_due(&self) -> Option<u64> {
        let window = self.window.as_ref()?;
        // What becomes of the first is heard of, not waited for.
        let is_known = self.writing.as_ref() != Some(&window.first);
        (!self.held.is_empty() && is_known).then_some(window.until)
    }

    /// Give up taking back what that was tried with for too long. Says
    /// whether there was any.
    pub fn expire(&mut self, now: u64) -> bool {
        let before = self.book.notices.len();
        self.book
            .notices
            .retain(|kept| kept.stage != Stage::ToTakeBack || kept.since + TAKE_BACK_FOR > now);
        self.book.notices.len() < before
    }

    /// Something to tell. An agent's later news takes the place of its
    /// earlier.
    pub fn add(&mut self, news: News) {
        self.held.retain(|item| item.news.agent != news.agent);
        self.held.push(Item { ready: news.ready, news });
    }

    /// What is not written yet, and since when it could have been.
    pub fn unsent(&self) -> impl Iterator<Item = (About, Option<u64>)> {
        let unwritten = self.at(Stage::ToWrite).flat_map(|kept| &kept.items);
        self.held.iter().chain(unwritten).map(|item| (item.about(), item.ready))
    }

    /// Have one gone: forgotten if it cannot have been written, and taken
    /// back otherwise.
    fn take_back(&mut self, id: &str, outcome: NoticeOutcome, now: u64) {
        let Some(at) = self.book.notices.iter().position(|kept| kept.id == id) else {
            return;
        };
        let kept = &mut self.book.notices[at];
        let was = kept.stage;
        if was == Stage::ToTakeBack {
            return;
        }
        kept.items.clear();
        kept.about.clear();
        if kept.attempts == 0 {
            self.book.notices.remove(at);
        } else {
            (kept.stage, kept.since) = (Stage::ToTakeBack, now);
        }
        if was == Stage::ToWrite
            && let Some(entry) = self.logged(id)
        {
            entry.outcome = outcome;
        }
    }

    /// Put what was not written yet back among what is held.
    fn unsend(&mut self, quiet: bool, now: u64) {
        let unwritten: Vec<(String, Vec<Item>)> =
            self.at(Stage::ToWrite).map(|kept| (kept.id.clone(), kept.items.clone())).collect();
        for (id, items) in unwritten {
            for mut item in items {
                if quiet {
                    item.ready = None;
                }
                if !self.held.iter().any(|held| held.news.agent == item.news.agent) {
                    self.held.push(item);
                }
            }
            self.take_back(&id, NoticeOutcome::NotNeeded, now);
        }
    }

    /// Notifications were turned off: nothing of them is to be left.
    pub fn clear(&mut self, now: u64) {
        self.held.clear();
        self.window = None;
        self.quiet = false;
        let all: Vec<String> = self.book.notices.iter().map(|kept| kept.id.clone()).collect();
        for id in all {
            self.take_back(&id, NoticeOutcome::NotNeeded, now);
        }
    }

    /// Bring everything up to date. `still` says whether an agent's wait
    /// goes on unseen, and `wanted` whether the user still wants to be told of
    /// what was not written yet. What is returned needs no telling any more.
    pub fn step(
        &mut self,
        now: u64,
        quiet: bool,
        stuck: bool,
        still: impl Fn(&About) -> bool,
        wanted: impl Fn(&News) -> bool,
    ) -> Vec<About> {
        let mut over = Vec::new();
        let mut gone = Vec::new();
        self.held.retain(|item| {
            let about = item.about();
            let keep = still(&about) && wanted(&item.news);
            if !keep {
                over.push(about);
            }
            keep
        });
        for kept in &mut self.book.notices {
            if kept.stage == Stage::ToTakeBack {
                continue;
            }
            let was_about_something = !kept.about.is_empty();
            kept.about.retain(|about| still(about) || (over.push(about.clone()), false).1);
            let mut outcome = NoticeOutcome::NotNeeded;
            if kept.stage == Stage::ToWrite {
                for item in &kept.items {
                    let (about, is_late) = (item.about(), item.is_late(now));
                    if (is_late || !wanted(&item.news)) && kept.about.contains(&about) {
                        kept.about.retain(|other| *other != about);
                        over.push(about);
                        if is_late {
                            outcome = NoticeOutcome::TooOld;
                        }
                    }
                }
                kept.items.retain(|item| kept.about.contains(&item.about()));
            }
            if kept.about.is_empty() && was_about_something {
                gone.push((kept.id.clone(), outcome));
            }
        }
        for (id, outcome) in gone {
            self.take_back(&id, outcome, now);
        }
        self.expire(now);

        if quiet {
            self.unsend(true, now);
            for item in &mut self.held {
                item.ready = None;
            }
            self.window = None;
            self.quiet = true;
            return over;
        }
        // All that waited for the end of the quiet hours is one.
        if std::mem::take(&mut self.quiet) {
            self.window = None;
        }
        if let Some(window) = &mut self.window {
            if now < window.until {
                return over;
            }
            // Whether the first got there says whether the next takes its
            // place. What comes until then is not of the burst any more.
            if self.writing.as_ref() == Some(&window.first) {
                window.gathered.get_or_insert_with(|| self.held.iter().map(Item::about).collect());
                return over;
            }
        }
        let (first, gathered) =
            self.window.take().map_or((None, None), |window| (Some(window.first), window.gathered));
        // If the first did not get there, all of it is still one to send.
        let mut later = Vec::new();
        if let Some(gathered) = gathered
            && !stuck
            && self.at(Stage::Written).any(|kept| Some(&kept.id) == first.as_ref())
        {
            (self.held, later) = std::mem::take(&mut self.held)
                .into_iter()
                .partition(|item| gathered.contains(&item.about()));
        }
        if !self.held.is_empty() {
            self.make(first, stuck, now);
        }
        if !later.is_empty() {
            self.held = later;
            self.make(None, stuck, now);
        }
        over
    }

    /// One notification of everything held, in the place of `first` if
    /// that is still on the phone.
    fn make(&mut self, first: Option<String>, stuck: bool, now: u64) {
        let of_first = |kept: &&Kept| Some(&kept.id) == first.as_ref();
        let replaced = self.at(Stage::Written).find(of_first).cloned();
        // It may have got there without a word of it. In the same thread
        // the phone shows one of the two.
        let unsure = self.at(Stage::ToWrite).find(of_first).filter(|kept| kept.attempts > 0);
        let thread = replaced.as_ref().or(unsure).map_or_else(name, |kept| kept.thread.clone());
        // What could not be sent so far goes with it: one when iCloud can
        // be reached again, not ten.
        if stuck || self.at(Stage::ToWrite).any(|kept| of_first(&kept)) {
            self.unsend(false, now);
        }
        let mut items = std::mem::take(&mut self.held);
        for item in &mut items {
            item.ready.get_or_insert(now);
        }
        if let Some(replaced) = &replaced {
            // Still waiting, and no longer told by the one that goes.
            let told = replaced.items.iter().filter(|item| {
                replaced.about.contains(&item.about())
                    && !items.iter().any(|new| new.news.agent == item.news.agent)
            });
            let told: Vec<Item> = told.cloned().collect();
            items.splice(0..0, told);
        }
        let id = name();
        self.book.notices.push(Kept {
            id: id.clone(),
            thread,
            about: items.iter().map(Item::about).collect(),
            stage: Stage::ToWrite,
            since: now,
            attempts: 0,
            items,
            replaces: replaced.as_ref().map(|replaced| replaced.id.clone()),
        });
        self.book.log.push(LoggedNotice {
            id: id.clone(),
            decided_at: now,
            written_at: None,
            withdrawn_at: None,
            attempts: 0,
            outcome: NoticeOutcome::Waiting,
        });
        let too_many = self.book.log.len().saturating_sub(LOGGED);
        self.book.log.drain(..too_many);
        if replaced.is_none() {
            self.window = Some(Window { until: now + GATHER_FOR, first: id, gathered: None });
        }
    }

    /// The next call to make. It counts as tried from here on, so what is
    /// kept must be saved before the call is made. Nothing is written
    /// unless it `may_write`, nor what is too old by now.
    pub fn next_call(&mut self, now: u64, may_write: bool) -> Option<Call> {
        let next = self.book.notices.iter_mut().find(|kept| {
            may_write
                && kept.stage == Stage::ToWrite
                && !kept.items.iter().any(|item| item.is_late(now))
        });
        if let Some(kept) = next {
            kept.attempts += 1;
            self.writing = Some(kept.id.clone());
            let (id, attempts) = (kept.id.clone(), kept.attempts);
            let call = Call::Write {
                id: id.clone(),
                thread: kept.thread.clone(),
                news: kept.items.iter().map(|item| item.news.clone()).collect(),
                update: kept.replaces.is_some(),
            };
            if let Some(entry) = self.logged(&id) {
                entry.attempts = attempts;
            }
            return Some(call);
        }
        self.at(Stage::ToTakeBack).next().map(|kept| Call::TakeBack { id: kept.id.clone() })
    }

    /// What came of a call. What is returned has been told, or never can
    /// be.
    pub fn done(&mut self, call: &Call, result: &Result<(), Trouble>, now: u64) -> Vec<About> {
        let id = call.id();
        self.writing = None;
        let Some(at) = self.book.notices.iter().position(|kept| kept.id == id) else {
            return Vec::new();
        };
        match (call, result) {
            (Call::Write { .. }, Ok(())) => {
                if let Some(entry) = self.logged(id) {
                    entry.written_at = Some(now);
                    entry.outcome = NoticeOutcome::Written;
                }
                let kept = &mut self.book.notices[at];
                let replaces = kept.replaces.take();
                // It may have been dealt with in the meantime.
                let told = if kept.stage == Stage::ToWrite {
                    (kept.stage, kept.since) = (Stage::Written, now);
                    kept.about.clone()
                } else {
                    Vec::new()
                };
                if let Some(replaced) = replaces {
                    self.take_back(&replaced, NoticeOutcome::NotNeeded, now);
                }
                told
            }
            (Call::Write { .. }, Err(trouble)) if trouble.is_final() => {
                let kept = self.book.notices.remove(at);
                if let Some(entry) = self.logged(id) {
                    entry.outcome = NoticeOutcome::Refused;
                }
                kept.about
            }
            (Call::TakeBack { .. }, Ok(())) => {
                self.book.notices.remove(at);
                if let Some(entry) = self.logged(id) {
                    // Also of one nobody knows to have been there.
                    entry.withdrawn_at = Some(now);
                    if entry.written_at.is_some() {
                        entry.outcome = NoticeOutcome::Withdrawn;
                    }
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::api::{NoticeKind, NotificationsUnavailable};

    /// A post with a clock, the agents still waiting, and everything that
    /// reached the database.
    #[derive(Default)]
    struct Bench {
        post: Post,
        now: u64,
        waiting: HashSet<String>,
        unwanted: HashSet<String>,
        quiet: bool,
        stuck: bool,
        calls: Vec<Call>,
    }

    fn unreachable() -> Trouble {
        Trouble::new(NotificationsUnavailable::Unreachable, "offline")
    }

    impl Bench {
        fn news(&mut self, agent: &str, kind: NoticeKind) {
            self.waiting.insert(agent.into());
            self.post.add(News {
                agent: agent.into(),
                key: "k".into(),
                kind,
                at: self.now,
                title: agent.into(),
                body: String::new(),
                worktree_id: None,
                ready: None,
            });
        }

        fn step(&mut self) -> Vec<About> {
            let waiting = self.waiting.clone();
            let unwanted = self.unwanted.clone();
            self.post.step(
                self.now,
                self.quiet,
                self.stuck,
                |about| waiting.contains(&about.agent),
                |news| !unwanted.contains(&news.agent),
            )
        }

        /// Step, and make every call there is.
        fn run(&mut self, after: u64) -> Vec<Call> {
            self.now += after;
            self.step();
            let mut made = Vec::new();
            while let Some(call) = self.post.next_call(self.now, true) {
                let result = if self.stuck { Err(unreachable()) } else { Ok(()) };
                self.post.done(&call, &result, self.now);
                made.push(call);
                if self.stuck {
                    break;
                }
            }
            self.calls.extend(made.clone());
            made
        }

        fn outcomes(&self) -> Vec<NoticeOutcome> {
            self.post.book().log.iter().map(|entry| entry.outcome).collect()
        }
    }

    fn agents(call: &Call) -> Vec<&str> {
        match call {
            Call::Write { news, .. } => news.iter().map(|news| news.agent.as_str()).collect(),
            Call::TakeBack { .. } => Vec::new(),
        }
    }

    #[test]
    fn one_is_written_at_once_and_taken_back_when_dealt_with() {
        let mut bench = Bench { now: 1000, ..Default::default() };
        bench.news("a", NoticeKind::NeedsInput);
        let calls = bench.run(0);
        assert_eq!(calls.iter().map(agents).collect::<Vec<_>>(), [["a"]]);
        assert!(bench.run(60_000).is_empty(), "once");
        bench.waiting.clear();
        let id = calls[0].id().to_owned();
        assert_eq!(bench.run(1000), [Call::TakeBack { id: id.clone() }]);
        assert!(bench.post.is_empty());
        let entry = &bench.post.book().log[0];
        assert_eq!((entry.decided_at, entry.written_at), (1000, Some(1000)));
        assert_eq!((entry.withdrawn_at, entry.outcome), (Some(62_000), NoticeOutcome::Withdrawn));
    }

    #[test]
    fn a_burst_is_one_notification_that_changes_once() {
        let mut bench = Bench::default();
        bench.news("a", NoticeKind::Finished);
        let first = bench.run(0).remove(0);
        for agent in ["b", "c", "d"] {
            bench.news(agent, NoticeKind::Finished);
            assert!(bench.run(2000).is_empty(), "gathered");
        }
        // One of them is answered before the ten seconds are over.
        bench.waiting.remove("c");
        assert_eq!(bench.post.next_due(), Some(GATHER_FOR));
        let calls = bench.run(4000);
        let (
            Call::Write { thread: was, update: false, .. },
            Call::Write { thread, update: true, .. },
        ) = (&first, &calls[0])
        else {
            panic!("{calls:?}");
        };
        assert_eq!((agents(&calls[0]), thread), (vec!["a", "b", "d"], was));
        assert_eq!(calls[1..], [Call::TakeBack { id: first.id().into() }]);
        // It stays until the last of them is dealt with.
        bench.waiting.remove("a");
        bench.waiting.remove("b");
        assert!(bench.run(1000).is_empty());
        bench.waiting.remove("d");
        assert_eq!(bench.run(1000), [Call::TakeBack { id: calls[0].id().into() }]);
        // A later one is a new notification.
        bench.news("e", NoticeKind::Finished);
        let Call::Write { thread: another, update: false, .. } = &bench.run(1000)[0] else {
            panic!("a new one");
        };
        assert_ne!(another, was);
    }

    #[test]
    fn quiet_hours_hold_everything_and_end_in_one() {
        let mut bench = Bench { quiet: true, ..Default::default() };
        for agent in ["a", "b", "c"] {
            bench.news(agent, NoticeKind::Finished);
            assert!(bench.run(3 * 60 * 60 * 1000).is_empty());
        }
        bench.waiting.remove("b");
        bench.quiet = false;
        let calls = bench.run(1000);
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(agents(&calls[0]), ["a", "c"], "however old, and not what was dealt with");
    }

    #[test]
    fn what_could_not_be_sent_when_quiet_hours_begin_waits_for_their_end() {
        let mut bench = Bench { stuck: true, ..Default::default() };
        bench.news("a", NoticeKind::NeedsInput);
        let tried = bench.run(0).remove(0);
        (bench.stuck, bench.quiet) = (false, true);
        // It may have got there, so it is taken back.
        assert_eq!(bench.run(1000), [Call::TakeBack { id: tried.id().into() }]);
        bench.quiet = false;
        let calls = bench.run(20 * 60 * 60 * 1000);
        assert_eq!(agents(&calls[0]), ["a"]);
        assert_ne!(calls[0].id(), tried.id());
    }

    #[test]
    fn offline_it_is_tried_again_gathered_and_given_up_in_the_end() {
        let mut bench = Bench { stuck: true, ..Default::default() };
        bench.news("a", NoticeKind::Finished);
        let first = bench.run(0).remove(0);
        assert_eq!(bench.run(5000)[0].id(), first.id(), "the same record again");
        bench.news("b", NoticeKind::NeedsInput);
        let both = bench.run(60_000).remove(0);
        assert_eq!(agents(&both), ["b", "a"], "one when it is back, not two");
        // An hour after it could first be sent, a finished turn is old.
        let later = bench.run(59 * 60 * 1000).remove(0);
        assert_eq!(agents(&later), ["b"]);
        assert_eq!(bench.step(), []);
        bench.now += 12 * 60 * 60 * 1000;
        assert_eq!(bench.step(), [About { agent: "b".into(), key: "k".into() }]);
        assert_eq!(bench.outcomes(), [NoticeOutcome::NotNeeded, NoticeOutcome::TooOld]);
        // What may have got there is taken back, for a day.
        bench.stuck = false;
        let back: Vec<Call> = bench.run(0);
        assert_eq!(back.len(), 2);
        assert!(back.iter().all(|call| matches!(call, Call::TakeBack { .. })));
        assert!(bench.post.is_empty());
    }

    #[test]
    fn taking_back_is_given_up_after_a_day() {
        let mut bench = Bench::default();
        bench.news("a", NoticeKind::Finished);
        bench.run(0);
        bench.waiting.clear();
        bench.stuck = true;
        assert_eq!(bench.run(1000).len(), 1);
        assert_eq!(bench.run(TAKE_BACK_FOR - 1).len(), 1);
        assert!(bench.run(1).is_empty() && bench.post.is_empty());
    }

    #[test]
    fn a_refused_one_is_not_tried_again() {
        let mut bench = Bench::default();
        bench.news("a", NoticeKind::Finished);
        bench.step();
        let call = bench.post.next_call(bench.now, true).unwrap();
        let refused = Trouble::new(NotificationsUnavailable::Refused, "full");
        assert_eq!(bench.post.done(&call, &Err(refused), 1).len(), 1, "settled");
        assert!(bench.post.next_call(bench.now, true).is_none() && bench.post.is_empty());
        assert_eq!(bench.outcomes(), [NoticeOutcome::Refused]);
    }

    #[test]
    fn dealt_with_while_it_is_being_written_it_is_taken_back() {
        let mut bench = Bench::default();
        bench.news("a", NoticeKind::NeedsInput);
        bench.step();
        let call = bench.post.next_call(bench.now, true).unwrap();
        bench.waiting.clear();
        bench.step();
        assert_eq!(bench.post.done(&call, &Ok(()), 1), [], "it was settled already");
        assert_eq!(bench.run(0), [Call::TakeBack { id: call.id().into() }]);
        assert_eq!(bench.outcomes(), [NoticeOutcome::Withdrawn]);
    }

    #[test]
    fn a_new_run_takes_back_what_it_cannot_vouch_for_and_keeps_the_rest() {
        let mut bench = Bench::default();
        bench.news("a", NoticeKind::NeedsInput);
        bench.run(0);
        bench.stuck = true;
        bench.news("b", NoticeKind::NeedsInput);
        bench.run(20_000);
        bench.news("c", NoticeKind::NeedsInput);
        bench.stuck = false;
        bench.now += 20_000;
        bench.step();
        let text = serde_json::to_string(&bench.post.book().notices).unwrap();
        let notices: Vec<Kept> = serde_json::from_str(&text).unwrap();
        assert_eq!(notices.len(), 3);
        let book = PostBook { notices, log: bench.post.book().log.clone() };
        let mut next = Bench { post: Post::new(book, bench.now), ..bench };
        next.calls.clear();
        // `a` stands; `b` may have got there; `c` was never tried.
        assert_eq!(next.run(0).len(), 1);
        assert_eq!(next.post.at(Stage::Written).count(), 1);
        assert_eq!(next.post.book().notices.len(), 1);
    }

    #[test]
    fn turned_off_nothing_is_left() {
        let mut bench = Bench::default();
        bench.news("a", NoticeKind::NeedsInput);
        bench.run(0);
        bench.news("b", NoticeKind::NeedsInput);
        bench.post.clear(1);
        assert_eq!(bench.run(20_000).len(), 1);
        assert!(bench.post.is_empty() && bench.run(20_000).is_empty());
    }

    #[test]
    fn what_may_not_be_written_waits_and_what_is_too_old_never_goes() {
        let mut bench = Bench::default();
        bench.news("a", NoticeKind::Finished);
        bench.step();
        assert_eq!(bench.post.next_call(0, false), None);
        let hour = 60 * 60 * 1000;
        assert_eq!(bench.post.next_call(hour, true), None, "nobody has gone through it yet");
        let call = bench.post.next_call(hour - 1, true).unwrap();
        bench.post.done(&call, &Ok(()), hour - 1);
        // Taking back is always allowed.
        bench.post.clear(hour);
        assert_eq!(
            bench.post.next_call(hour, false),
            Some(Call::TakeBack { id: call.id().to_owned() })
        );
        // And given up by itself, with nobody going through anything.
        assert!(!bench.post.expire(hour + TAKE_BACK_FOR - 1) && bench.post.has_calls());
        assert!(bench.post.expire(hour + TAKE_BACK_FOR) && !bench.post.has_calls());
    }

    #[test]
    fn a_burst_waits_for_its_first_to_get_there() {
        for arrives in [true, false] {
            let mut bench = Bench::default();
            bench.news("a", NoticeKind::NeedsInput);
            bench.step();
            let first = bench.post.next_call(0, true).unwrap();
            let Call::Write { thread, .. } = first.clone() else { panic!("{first:?}") };
            bench.news("b", NoticeKind::NeedsInput);
            bench.now = GATHER_FOR + 1;
            bench.step();
            assert_eq!(bench.post.book().notices.len(), 1, "its call is not over");
            assert_eq!(bench.post.next_due(), None, "which wakes whoever waits");
            let result = if arrives { Ok(()) } else { Err(unreachable()) };
            bench.post.done(&first, &result, bench.now);
            bench.step();
            let second = bench.post.next_call(bench.now, true).unwrap();
            assert_eq!(agents(&second), if arrives { ["a", "b"] } else { ["b", "a"] });
            let Call::Write { thread: same, update, .. } = second else { panic!() };
            // Without a word of the first, it may be there all the same.
            assert_eq!((same, update), (thread, arrives));
        }
    }

    #[test]
    fn a_slow_first_does_not_make_the_burst_longer() {
        for (gathered, arrives) in [(false, true), (true, true), (false, false), (true, false)] {
            let mut bench = Bench::default();
            bench.news("a", NoticeKind::Finished);
            bench.step();
            let first = bench.post.next_call(0, true).unwrap();
            if gathered {
                bench.news("b", NoticeKind::Finished);
            }
            bench.now = GATHER_FOR;
            bench.step();
            bench.now = 15_000;
            bench.news("c", NoticeKind::Finished);
            bench.step();
            assert_eq!(bench.post.book().notices.len(), 1, "one call at a time");
            bench.now = 18_000;
            let result = if arrives { Ok(()) } else { Err(unreachable()) };
            bench.post.done(&first, &result, bench.now);
            let writes: Vec<(Vec<String>, bool)> = bench
                .run(0)
                .iter()
                .filter_map(|call| match call {
                    Call::Write { update, .. } => {
                        Some((agents(call).into_iter().map(String::from).collect(), *update))
                    }
                    Call::TakeBack { .. } => None,
                })
                .collect();
            let all = |agents: &[&str]| agents.iter().map(|agent| agent.to_string()).collect();
            let expected: Vec<(Vec<String>, bool)> = match (gathered, arrives) {
                (false, true) => vec![(all(&["c"]), false)],
                (true, true) => vec![(all(&["a", "b"]), true), (all(&["c"]), false)],
                // The first was not there: it is all still to be told.
                (false, false) => vec![(all(&["c", "a"]), false)],
                (true, false) => vec![(all(&["b", "c", "a"]), false)],
            };
            assert_eq!(writes, expected, "gathered {gathered}, arrives {arrives}");
        }
    }

    #[test]
    fn what_is_no_longer_wanted_is_dropped_before_it_is_written() {
        // Held over quiet hours, and waiting for iCloud.
        for quiet in [true, false] {
            let mut bench = Bench { quiet, stuck: !quiet, ..Default::default() };
            bench.news("a", NoticeKind::NeedsInput);
            bench.news("b", NoticeKind::NeedsInput);
            bench.step();
            bench.unwanted.insert("a".into());
            assert_eq!(bench.step().iter().map(|about| &about.agent).collect::<Vec<_>>(), ["a"]);
            (bench.quiet, bench.stuck) = (false, false);
            assert_eq!(bench.run(0).iter().map(agents).collect::<Vec<_>>(), [["b"]]);
        }
        // One that is on the phone stays there until it is dealt with.
        let mut bench = Bench::default();
        bench.news("a", NoticeKind::NeedsInput);
        bench.run(0);
        bench.unwanted.insert("a".into());
        assert!(bench.run(1000).is_empty());
    }

    #[test]
    fn one_goes_on_as_old_as_it_was() {
        let mut bench = Bench { now: 5000, stuck: true, ..Default::default() };
        bench.news("a", NoticeKind::Finished);
        assert_eq!(bench.post.unsent().map(|(_, ready)| ready).collect::<Vec<_>>(), [None]);
        bench.step();
        assert_eq!(bench.post.unsent().map(|(_, ready)| ready).collect::<Vec<_>>(), [Some(5000)]);
        // Another run adds it with the time this one kept.
        let mut bench = Bench { now: 60 * 60 * 1000, stuck: true, ..Default::default() };
        bench.waiting.insert("a".into());
        let news = |ready| News {
            agent: "a".into(),
            key: "k".into(),
            kind: NoticeKind::Finished,
            at: 0,
            title: String::new(),
            body: String::new(),
            worktree_id: None,
            ready,
        };
        bench.post.add(news(Some(5000)));
        bench.step();
        bench.now += 5000;
        bench.step();
        assert_eq!(bench.outcomes(), [NoticeOutcome::TooOld]);
        // Quiet hours start it again.
        bench.post.add(news(Some(5000)));
        bench.quiet = true;
        bench.step();
        assert_eq!(bench.post.unsent().map(|(_, ready)| ready).collect::<Vec<_>>(), [None]);
    }

    #[test]
    fn taking_back_what_nobody_knows_to_be_there_is_logged() {
        let mut bench = Bench { stuck: true, ..Default::default() };
        bench.news("a", NoticeKind::NeedsInput);
        bench.step();
        let call = bench.post.next_call(0, true).unwrap();
        bench.post.done(&call, &Err(unreachable()), 0);
        bench.waiting.clear();
        bench.stuck = false;
        assert_eq!(bench.run(700), [Call::TakeBack { id: call.id().to_owned() }]);
        let entry = &bench.post.book().log[0];
        assert_eq!((entry.written_at, entry.withdrawn_at), (None, Some(700)));
        assert_eq!(entry.outcome, NoticeOutcome::NotNeeded);
    }
}
