//! Which agents deserve a notification on the phone
//! (docs/companion-api.md, "What is worth a notification").
//!
//! The desktop's own rules decide (`tempest_core::attention`). Around them
//! this adds what a phone needs: what counts as looking when nobody may be
//! at the Mac, agents that end, and remembering across restarts what was
//! already told. Pure: times and facts come in, news comes out.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use tempest_core::attention::{Activity, Attention, Effect};
use tempest_core::config::ResolvedNotificationsConfig;

use crate::api::NoticeKind;
use crate::model::{Doing, Watched};

/// Somebody who used the Mac this long ago is still taken to be at it.
pub const AT_THE_MAC_FOR: u64 = 2 * 60 * 1000;
/// herdr-core says that an agent stopped, and then counts the turn. How
/// long the second is waited for.
const COUNTED_WITHIN: u64 = 1000;
/// A turn or an end this old is not news to a daemon that only now finds it.
const NEWS_FOR: u64 = 60 * 60 * 1000;
/// Nor is a prompt this old.
const PROMPT_NEWS_FOR: u64 = 12 * 60 * 60 * 1000;

/// How long news of this kind is worth sending once it could be.
pub fn matters_for(kind: NoticeKind) -> u64 {
    match kind {
        NoticeKind::NeedsInput => PROMPT_NEWS_FOR,
        NoticeKind::Finished | NoticeKind::Exited => NEWS_FOR,
    }
}

/// Something to tell the phone about one agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct News {
    pub agent: String,
    /// Names the wait (`Watched::key`).
    pub key: String,
    pub kind: NoticeKind,
    pub at: u64,
    pub title: String,
    pub body: String,
    pub worktree_id: Option<String>,
    /// Since when it could have been sent, if an earlier run could have.
    pub ready: Option<u64>,
}

/// A wait that was decided on and is not sent yet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unsent {
    pub key: String,
    /// Since when it could have been sent. Quiet hours do not count.
    pub ready: Option<u64>,
}

impl Unsent {
    /// Whether it has waited so long to be sent that it no longer matters.
    fn is_late(&self, kind: NoticeKind, now: u64) -> bool {
        self.ready.is_some_and(|ready| ready + matters_for(kind) <= now)
    }
}

/// What was told of which wait, kept across restarts: for each agent, the
/// key of the last one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Told {
    /// Told, seen, or not worth telling.
    pub settled: BTreeMap<String, String>,
    pub unsent: BTreeMap<String, Unsent>,
}

/// What is known at one moment.
pub struct Now<'a> {
    pub ms: u64,
    pub agents: &'a BTreeMap<String, Watched>,
    /// Agents in front of somebody on a phone.
    pub open: &'a HashSet<String>,
    /// When the Mac was last used, if it is not locked.
    pub used_at: Option<u64>,
    /// The kinds wanted, and the worktrees muted on the desktop.
    pub config: &'a ResolvedNotificationsConfig,
    pub exited: bool,
}

impl Now<'_> {
    /// Whether the user wants this kind of news of this agent, by what is
    /// chosen now.
    pub fn wants(&self, kind: NoticeKind, agent: &Watched) -> bool {
        let chosen = match kind {
            NoticeKind::NeedsInput => self.config.notify_on_needs_input,
            NoticeKind::Finished => self.config.notify_on_turn_finished,
            NoticeKind::Exited => self.exited,
        };
        chosen
            && (kind == NoticeKind::NeedsInput || agent.subject.notify_on_complete)
            && !self.config.muted_worktree_paths.contains(&agent.subject.worktree_path)
    }
}

pub struct Decider {
    attention: Attention,
    told: Told,
    /// With nothing known of what was told before, what waits already is
    /// not news.
    begin: bool,
    /// When the Mac was last known to be used.
    used_at: u64,
    /// When it was last found with its screen unlocked, and whether the
    /// screen is locked now.
    unlocked_at: u64,
    locked: bool,
    /// Waits that were looked at on a phone.
    looked_at: HashMap<String, String>,
    /// What each agent was last doing, and the key of it.
    before: HashMap<String, (Doing, String)>,
    /// Who still waits for the user, and the key of it.
    waiting: HashMap<String, String>,
    /// Nothing was known of the agents for a while.
    blind: bool,
    /// Waits an earlier run could have sent, and since when.
    resumed: HashMap<String, (String, u64)>,
}

impl Decider {
    /// `told` is what an earlier run kept. Without it, everything waiting
    /// counts as told.
    pub fn new(told: Option<Told>) -> Decider {
        Decider {
            attention: Attention::new(),
            begin: told.is_none(),
            told: told.unwrap_or_default(),
            used_at: 0,
            unlocked_at: 0,
            locked: false,
            looked_at: HashMap::new(),
            before: HashMap::new(),
            waiting: HashMap::new(),
            blind: false,
            resumed: HashMap::new(),
        }
    }

    pub fn told(&self) -> &Told {
        &self.told
    }

    /// Whether this wait goes on, with nobody having seen it.
    pub fn still_waits(&self, agent: &str, key: &str) -> bool {
        self.waiting.get(agent).is_some_and(|waiting| waiting == key)
    }

    /// When to look again even if nothing changes.
    pub fn next_due(&self) -> Option<u64> {
        self.attention.next_due()
    }

    /// The agents cannot be seen just now. What they did meanwhile is
    /// worked out from how they are found.
    pub fn lost_sight(&mut self) {
        self.blind = true;
    }

    /// It has been sent, or never will be.
    pub fn settle(&mut self, agent: &str, key: &str) {
        if self.told.unsent.get(agent).is_some_and(|unsent| unsent.key == key) {
            self.told.unsent.remove(agent);
        }
        self.told.settled.insert(agent.to_owned(), key.to_owned());
    }

    /// It waits to be sent, and could have been since `ready`: for another
    /// run to go on from.
    pub fn waits_to_go(&mut self, agent: &str, key: &str, ready: Option<u64>) {
        if let Some(unsent) = self.told.unsent.get_mut(agent).filter(|unsent| unsent.key == key) {
            unsent.ready = ready;
        }
    }

    /// Whether what was on screen at `at` was seen by anybody: not behind
    /// a locked screen, however short a time ago somebody was there.
    fn somebody_saw(&self, at: u64) -> bool {
        self.used_at + AT_THE_MAC_FOR >= at && (!self.locked || at <= self.unlocked_at)
    }

    /// Look at every agent, and say what there is to tell.
    pub fn look(&mut self, now: &Now) -> Vec<News> {
        self.locked = now.used_at.is_none();
        if let Some(used_at) = now.used_at {
            self.used_at = self.used_at.max(used_at);
            self.unlocked_at = now.ms;
        }
        let alive: HashSet<String> = now
            .agents
            .values()
            .filter(|agent| !matches!(agent.doing, Doing::Ended { .. }))
            .map(|agent| agent.id.clone())
            .collect();
        self.attention.retain(&alive, now.config);
        let open = now.open.intersection(&alive).cloned();
        self.attention.set_visibility(true, open, now.ms, now.config);
        self.looked_at.retain(|id, _| now.agents.contains_key(id));
        self.told.settled.retain(|id, _| now.agents.contains_key(id));
        let is_at = |id: &String, key: &str| now.agents.get(id).is_some_and(|a| a.key == key);
        self.told.unsent.retain(|id, unsent| is_at(id, &unsent.key));
        self.resumed.retain(|id, (key, _)| is_at(id, key));
        self.waiting.clear();

        // One that has just stopped is as it was until its turn is counted.
        let settled: Vec<&Watched> = now
            .agents
            .values()
            .filter(|agent| !agent.settling || agent.since + COUNTED_WITHIN <= now.ms)
            .collect();
        let mut news = Vec::new();
        for agent in settled.iter().copied() {
            if now.open.contains(&agent.id) {
                self.looked_at.insert(agent.id.clone(), agent.key.clone());
            }
            if let Doing::Ended { by_itself, error, unseen } = &agent.doing {
                news.extend(self.ended(now, agent, *by_itself, error.as_deref(), *unseen));
            } else {
                self.observe(now, agent);
            }
        }
        for effect in self.attention.tick(now.ms, now.config) {
            let Effect::Notify(notification) = effect else {
                continue;
            };
            let Some(agent) = notification.terminal_id.and_then(|id| now.agents.get(&id)) else {
                continue;
            };
            news.push(News {
                agent: agent.id.clone(),
                key: agent.key.clone(),
                kind: match agent.doing {
                    Doing::NeedsInput => NoticeKind::NeedsInput,
                    _ => NoticeKind::Finished,
                },
                at: agent.since,
                title: notification.title,
                body: notification.body,
                worktree_id: agent.worktree_id.clone(),
                ready: self.resumed.get(&agent.id).map(|(_, ready)| *ready),
            });
        }
        for item in &news {
            let unsent = Unsent { key: item.key.clone(), ready: item.ready };
            self.told.unsent.insert(item.agent.clone(), unsent);
        }
        // What is over and was not worth telling must not be news after a
        // restart.
        for agent in settled {
            let over =
                matches!(agent.doing, Doing::NeedsInput | Doing::Finished | Doing::Ended { .. })
                    && !self.attention.is_pending(&agent.id)
                    && !self.told.unsent.contains_key(&agent.id);
            if over && self.told.settled.get(&agent.id) != Some(&agent.key) {
                self.told.settled.insert(agent.id.clone(), agent.key.clone());
            }
            self.before.insert(agent.id.clone(), (agent.doing.clone(), agent.key.clone()));
        }
        self.before.retain(|id, _| now.agents.contains_key(id));
        (self.begin, self.blind) = (false, false);
        news
    }

    /// A running agent: what the desktop's rules are told of it.
    fn observe(&mut self, now: &Now, agent: &Watched) {
        let id = agent.id.as_str();
        let seen = agent.seen_at.is_some_and(|at| self.somebody_saw(at))
            || self.looked_at.get(id) == Some(&agent.key);
        let waits = matches!(agent.doing, Doing::NeedsInput | Doing::Finished) && !seen;
        if waits {
            self.waiting.insert(id.to_owned(), agent.key.clone());
        }
        let activity = match agent.doing {
            Doing::NeedsInput => Activity::NeedsInput,
            Doing::Working => Activity::Working,
            Doing::Finished if waits => Activity::DoneUnseen,
            _ => Activity::Idle,
        };
        let was = self.attention.state(id);
        let tell = |attention: &mut Attention, activity| {
            attention.observe(id, agent.subject.clone(), Some(activity), now.ms, now.config);
        };
        // Two waits with so short a turn between them that nobody saw it.
        let another = self.before.get(id).is_some_and(|(_, key)| *key != agent.key);
        if was == Some(activity) && activity.is_waiting() && another {
            tell(&mut self.attention, Activity::Working);
        }
        tell(&mut self.attention, activity);
        if was.is_none() && activity.is_waiting() {
            let kind = match activity {
                Activity::NeedsInput => NoticeKind::NeedsInput,
                _ => NoticeKind::Finished,
            };
            // It is decided on anew, as old as it was.
            let unsent = self.told.unsent.remove(id);
            let known = self.begin
                || self.told.settled.get(id) == Some(&agent.key)
                || match &unsent {
                    Some(unsent) => unsent.is_late(kind, now.ms),
                    None => agent.since + matters_for(kind) < now.ms,
                };
            self.attention.found_waiting(id, known, now.ms);
            if let Some(Unsent { key, ready: Some(ready) }) = unsent {
                self.resumed.insert(id.to_owned(), (key, ready));
            }
        } else if self.blind && another && activity == Activity::DoneUnseen {
            // A turn that began and ended out of sight: nobody knows how
            // long it took.
            let is_old = agent.since + matters_for(NoticeKind::Finished) < now.ms;
            self.attention.found_waiting(id, is_old, now.ms);
        }
        if activity == Activity::NeedsInput && seen {
            self.attention.mark_seen(id, now.ms, now.config);
        }
    }

    /// An agent that ended. Only the daemon tells of those.
    fn ended(
        &mut self,
        now: &Now,
        agent: &Watched,
        by_itself: bool,
        error: Option<&str>,
        unseen: bool,
    ) -> Option<News> {
        let id = agent.id.as_str();
        let before = self.before.get(id);
        if self.looked_at.get(id) != Some(&agent.key) {
            self.waiting.insert(id.to_owned(), agent.key.clone());
        }
        if self.begin
            || self.told.settled.get(id) == Some(&agent.key)
            // Decided on already, in this run.
            || before.is_some_and(|(_, key)| *key == agent.key)
            || self.looked_at.get(id) == Some(&agent.key)
        {
            return None;
        }
        let unsent = self.told.unsent.get(id).filter(|unsent| unsent.key == agent.key);
        let was_busy =
            before.is_some_and(|(doing, _)| matches!(doing, Doing::Working | Doing::NeedsInput));
        let wanted = now.wants(NoticeKind::Exited, agent)
            && by_itself
            && (error.is_some() || unseen || was_busy || unsent.is_some())
            && match unsent {
                Some(unsent) => !unsent.is_late(NoticeKind::Exited, now.ms),
                None => agent.since + matters_for(NoticeKind::Exited) >= now.ms,
            };
        wanted.then(|| News {
            agent: agent.id.clone(),
            key: agent.key.clone(),
            kind: NoticeKind::Exited,
            at: agent.since,
            title: format!(
                "{} · {}",
                agent.subject.worktree_display(),
                agent.subject.agent_display()
            ),
            body: match error {
                Some(error) => format!("Ended with an error ({error})"),
                None => "Ended".to_owned(),
            },
            worktree_id: agent.worktree_id.clone(),
            ready: unsent.and_then(|unsent| unsent.ready),
        })
    }
}

#[cfg(test)]
mod tests {
    use tempest_core::attention::Subject;
    use tempest_core::config::NotificationsConfig;

    use super::*;

    const START: u64 = 1_800_000_000_000;
    const MINUTE: u64 = 60_000;

    /// A daemon's view of some agents, with a clock.
    struct Bench {
        decider: Decider,
        agents: BTreeMap<String, Watched>,
        open: HashSet<String>,
        used_at: Option<u64>,
        config: ResolvedNotificationsConfig,
        exited: bool,
        now: u64,
    }

    impl Bench {
        fn new(told: Option<Told>) -> Bench {
            Bench {
                decider: Decider::new(told),
                agents: BTreeMap::new(),
                open: HashSet::new(),
                used_at: None,
                config: NotificationsConfig::resolve(None),
                exited: true,
                now: START,
            }
        }

        /// The agent does something else, for its `turn`th turn.
        fn is(&mut self, id: &str, doing: Doing, turn: u64) {
            let key = match doing {
                Doing::Ended { .. } => "1.ended.5".to_owned(),
                _ => format!("1.turn.{turn}"),
            };
            let agent = Watched {
                id: id.into(),
                subject: Subject {
                    worktree_path: format!("/w/{id}"),
                    worktree_name: Some("fix-login".into()),
                    kind: "claude".into(),
                    ..Default::default()
                },
                worktree_id: None,
                doing,
                key,
                since: self.now,
                seen_at: None,
                settling: false,
            };
            self.agents.insert(id.into(), agent);
        }

        fn seen(&mut self, id: &str) {
            self.agents.get_mut(id).unwrap().seen_at = Some(self.now);
        }

        /// Look now, and every tenth of a second for `ms`: what was told.
        fn run(&mut self, ms: u64) -> Vec<(String, NoticeKind)> {
            let until = self.now + ms;
            let mut told = Vec::new();
            loop {
                let news = self.decider.look(&Now {
                    ms: self.now,
                    agents: &self.agents,
                    open: &self.open,
                    used_at: self.used_at,
                    config: &self.config,
                    exited: self.exited,
                });
                told.extend(news.into_iter().map(|news| (news.agent, news.kind)));
                if self.now >= until {
                    return told;
                }
                self.now += 100;
            }
        }

        fn waits(&self, id: &str) -> bool {
            self.decider.still_waits(id, &self.agents[id].key)
        }

        /// The daemon starts again after `ms`, with what it kept.
        fn restarts(self, ms: u64) -> Bench {
            let told = serde_json::to_string(self.decider.told()).unwrap();
            let decider = Decider::new(Some(serde_json::from_str(&told).unwrap()));
            Bench { decider, now: self.now + ms, ..self }
        }
    }

    fn ended(by_itself: bool, error: Option<&str>, unseen: bool) -> Doing {
        Doing::Ended { by_itself, error: error.map(str::to_owned), unseen }
    }

    fn needs_input() -> Vec<(String, NoticeKind)> {
        vec![("a".into(), NoticeKind::NeedsInput)]
    }

    fn finished() -> Vec<(String, NoticeKind)> {
        vec![("a".into(), NoticeKind::Finished)]
    }

    /// One that has worked for a minute.
    fn working() -> Bench {
        let mut bench = Bench::new(Some(Told::default()));
        bench.is("a", Doing::Working, 1);
        assert_eq!(bench.run(MINUTE), []);
        bench
    }

    #[test]
    fn a_prompt_and_a_finished_turn_are_told_once() {
        let mut bench = working();
        bench.is("a", Doing::NeedsInput, 2);
        assert_eq!(bench.run(300), [], "it may be answered at once");
        assert_eq!(bench.run(5 * MINUTE), needs_input());
        assert!(bench.waits("a"));
        bench.is("a", Doing::Working, 2);
        assert_eq!(bench.run(MINUTE), []);
        bench.is("a", Doing::Finished, 3);
        assert_eq!(bench.run(1400), []);
        assert_eq!(bench.run(5 * MINUTE), finished());
        // A second prompt right after the first was answered.
        bench.is("a", Doing::NeedsInput, 4);
        assert_eq!(bench.run(MINUTE), needs_input());
        bench.is("a", Doing::NeedsInput, 5);
        assert_eq!(bench.run(MINUTE), needs_input());
    }

    #[test]
    fn the_desktops_rules_hold() {
        // Too short a turn.
        let mut bench = Bench::new(Some(Told::default()));
        bench.is("a", Doing::Working, 1);
        bench.run(1000);
        bench.is("a", Doing::Finished, 2);
        assert_eq!(bench.run(MINUTE), []);
        // `notify_on_complete` silences a finished turn, not a prompt.
        let quiet = |bench: &mut Bench| {
            bench.agents.get_mut("a").unwrap().subject.notify_on_complete = false;
        };
        let mut bench = working();
        bench.is("a", Doing::Finished, 2);
        quiet(&mut bench);
        assert_eq!(bench.run(MINUTE), []);
        bench.is("a", Doing::NeedsInput, 3);
        quiet(&mut bench);
        assert_eq!(bench.run(MINUTE), needs_input());
        // A muted worktree, and kinds that are not wanted.
        let mut bench = working();
        bench.config.muted_worktree_paths = vec!["/w/a".into()];
        bench.is("a", Doing::NeedsInput, 2);
        assert_eq!(bench.run(MINUTE), []);
        let mut bench = working();
        bench.config.notify_on_needs_input = false;
        bench.is("a", Doing::NeedsInput, 2);
        assert_eq!(bench.run(MINUTE), []);
        // And it is not told later, when they are wanted again.
        bench.config.notify_on_needs_input = true;
        assert_eq!(bench.run(MINUTE), []);
        assert_eq!(bench.restarts(1000).run(MINUTE), []);
    }

    #[test]
    fn on_screen_counts_only_with_somebody_there() {
        // At the Mac, with the agent in front.
        for doing in [Doing::Finished, Doing::NeedsInput] {
            let mut bench = working();
            bench.used_at = Some(bench.now - MINUTE);
            bench.is("a", doing, 2);
            bench.run(200);
            bench.seen("a");
            assert_eq!(bench.run(5 * MINUTE), []);
            assert!(!bench.waits("a"));
            assert_eq!(bench.restarts(MINUTE).run(MINUTE), [], "nor after a restart");
        }
        // Gone for three minutes, with Tempest left in front.
        let mut bench = working();
        bench.used_at = Some(bench.now - 3 * MINUTE);
        bench.is("a", Doing::Finished, 2);
        bench.run(200);
        bench.seen("a");
        assert_eq!(bench.run(5 * MINUTE), finished());
        assert!(bench.waits("a"));
        // With the screen locked nothing is known, and nobody is there.
        bench.used_at = None;
        bench.run(MINUTE);
        assert!(bench.waits("a"));
        // Back at the Mac, where it is still in front: seen.
        bench.used_at = Some(bench.now);
        bench.run(1000);
        assert!(!bench.waits("a"));
        bench.used_at = None;
        bench.run(5 * MINUTE);
        assert!(!bench.waits("a"), "and it stays seen");
    }

    #[test]
    fn what_is_open_on_a_phone_is_not_told() {
        let mut bench = working();
        bench.open.insert("a".into());
        bench.is("a", Doing::NeedsInput, 2);
        assert_eq!(bench.run(MINUTE), []);
        // Looked at is looked at, when the phone is put away too.
        bench.open.clear();
        assert_eq!(bench.run(MINUTE), []);
        assert!(!bench.waits("a"));
        // The next one is told, and opening it there is enough.
        bench.is("a", Doing::NeedsInput, 3);
        assert_eq!(bench.run(MINUTE), needs_input());
        bench.open.insert("a".into());
        bench.run(100);
        assert!(!bench.waits("a"));
    }

    #[test]
    fn starting_again_tells_nothing_twice_and_loses_nothing() {
        let mut bench = working();
        bench.is("a", Doing::NeedsInput, 2);
        assert_eq!(bench.run(MINUTE), needs_input());
        bench.decider.settle("a", "1.turn.2");
        let mut bench = bench.restarts(MINUTE);
        assert_eq!(bench.run(MINUTE), [], "it was sent");
        assert!(bench.waits("a"), "and still waits");
        // Another came while the daemon was away.
        bench.is("a", Doing::NeedsInput, 3);
        let mut bench = bench.restarts(MINUTE);
        assert_eq!(bench.run(MINUTE), needs_input());
        // Decided on, but not sent before it stopped.
        let mut bench = bench.restarts(3 * 60 * MINUTE);
        assert_eq!(bench.run(MINUTE), needs_input());
    }

    #[test]
    fn old_news_is_not_told() {
        for (doing, age) in [(Doing::Finished, 61 * MINUTE), (Doing::NeedsInput, 721 * MINUTE)] {
            let mut bench = Bench::new(Some(Told::default()));
            bench.is("a", doing, 2);
            assert_eq!(bench.restarts(age).run(MINUTE), []);
        }
        let mut bench = Bench::new(Some(Told::default()));
        bench.is("a", Doing::Finished, 2);
        assert_eq!(bench.restarts(50 * MINUTE).run(MINUTE), finished());
        // Held over quiet hours, it was news when it came.
        let mut bench = working();
        bench.is("a", Doing::Finished, 2);
        assert_eq!(bench.run(MINUTE), finished());
        assert_eq!(bench.restarts(8 * 60 * MINUTE).run(MINUTE), finished());
        // It could be sent, and was not: it is as old as it was.
        for (away, told) in [(30, finished()), (60, Vec::new())] {
            let mut bench = working();
            bench.is("a", Doing::Finished, 2);
            assert_eq!(bench.run(MINUTE), finished());
            let ready = bench.now;
            bench.decider.waits_to_go("a", "1.turn.2", Some(ready));
            let mut bench = bench.restarts(away * MINUTE);
            assert_eq!(bench.run(MINUTE), told, "after {away} minutes");
            if !told.is_empty() {
                assert_eq!(bench.decider.told().unsent["a"].ready, Some(ready));
            }
        }
    }

    #[test]
    fn nobody_sees_what_comes_up_behind_a_locked_screen() {
        // Seen a moment before the screen was locked, and right after.
        for (locked_first, told) in [(false, Vec::new()), (true, needs_input())] {
            let mut bench = working();
            bench.used_at = Some(bench.now);
            bench.run(1000);
            if locked_first {
                bench.used_at = None;
                bench.run(1000);
            }
            bench.is("a", Doing::NeedsInput, 2);
            bench.seen("a");
            bench.run(0);
            bench.used_at = None;
            bench.now += 100;
            assert_eq!(bench.run(MINUTE), told, "{locked_first}");
            // Back at the Mac, where it is still in front.
            bench.used_at = Some(bench.now);
            bench.run(0);
            assert!(!bench.waits("a"));
        }
    }

    #[test]
    fn what_is_wanted_is_asked_of_the_choices_now() {
        let mut bench = working();
        let wants = |bench: &Bench, kind| {
            let now = Now {
                ms: bench.now,
                agents: &bench.agents,
                open: &bench.open,
                used_at: None,
                config: &bench.config,
                exited: bench.exited,
            };
            now.wants(kind, &bench.agents["a"])
        };
        let all = [NoticeKind::NeedsInput, NoticeKind::Finished, NoticeKind::Exited];
        assert_eq!(all.map(|kind| wants(&bench, kind)), [true; 3]);
        bench.agents.get_mut("a").unwrap().subject.notify_on_complete = false;
        assert_eq!(all.map(|kind| wants(&bench, kind)), [true, false, false]);
        bench.config.muted_worktree_paths.push("/w/a".into());
        assert_eq!(all.map(|kind| wants(&bench, kind)), [false; 3]);
    }

    #[test]
    fn what_waits_when_they_are_turned_on_is_not_news() {
        let mut bench = Bench::new(None);
        bench.is("a", Doing::NeedsInput, 2);
        bench.is("b", Doing::Finished, 2);
        bench.is("c", ended(true, Some("exit code 1"), true), 2);
        assert_eq!(bench.run(MINUTE), []);
        assert_eq!(bench.decider.told().settled.len(), 3);
        // What comes after is, a new agent's first prompt included.
        bench.is("d", Doing::NeedsInput, 1);
        assert_eq!(bench.run(MINUTE), [("d".to_owned(), NoticeKind::NeedsInput)]);
    }

    #[test]
    fn a_turn_nobody_saw_while_herdr_core_was_away_is_told() {
        let mut bench = working();
        bench.is("a", Doing::Finished, 2);
        bench.used_at = Some(bench.now);
        bench.seen("a");
        assert_eq!(bench.run(1000), []);
        bench.used_at = None;
        bench.decider.lost_sight();
        bench.now += 10 * MINUTE;
        bench.is("a", Doing::Finished, 3);
        assert_eq!(bench.run(MINUTE), finished());
        // Not one that is hours old by the time it is back.
        bench.decider.lost_sight();
        bench.is("a", Doing::Finished, 4);
        bench.now += 3 * 60 * MINUTE;
        assert_eq!(bench.run(MINUTE), []);
    }

    #[test]
    fn a_look_between_the_stop_and_its_turn_loses_nothing() {
        // The first turn, and a later one. What is seen between is idle
        // with the turn as it was.
        for (turn, between) in [(0, Doing::Nothing), (4, Doing::Finished)] {
            let mut bench = Bench::new(Some(Told::default()));
            bench.is("a", Doing::Working, turn);
            assert_eq!(bench.run(MINUTE), []);
            bench.is("a", between.clone(), turn);
            bench.agents.get_mut("a").unwrap().settling = true;
            assert_eq!(bench.run(0), []);
            bench.is("a", Doing::Finished, turn + 1);
            assert_eq!(bench.run(MINUTE), finished(), "after turn {turn}");
            // A turn that is never counted is not waited for.
            bench.is("a", Doing::Working, turn + 1);
            bench.run(MINUTE);
            bench.is("a", Doing::Nothing, turn + 1);
            bench.agents.get_mut("a").unwrap().settling = true;
            bench.run(MINUTE);
            assert!(!bench.waits("a"));
            assert_eq!(bench.decider.attention.state("a"), Some(Activity::Idle));
        }
    }

    #[test]
    fn an_end_is_news_when_nobody_meant_it() {
        let tell = |before: Doing, end: Doing| {
            let mut bench = working();
            bench.is("a", before, 2);
            bench.run(MINUTE);
            bench.is("a", end, 2);
            let told = bench.run(MINUTE);
            assert_eq!(bench.restarts(MINUTE).run(MINUTE).is_empty(), told.is_empty());
            told.len()
        };
        assert_eq!(tell(Doing::Working, ended(true, None, false)), 1);
        assert_eq!(tell(Doing::NeedsInput, ended(true, None, false)), 1);
        assert_eq!(tell(Doing::Nothing, ended(true, Some("exit code 1"), false)), 1);
        assert_eq!(tell(Doing::Finished, ended(true, None, true)), 1);
        assert_eq!(tell(Doing::Nothing, ended(true, None, false)), 0, "somebody typed /exit");
        assert_eq!(tell(Doing::Working, ended(false, Some("signal 15"), true)), 0, "killed");
        // Only if it is wanted, and not one from before the last hour.
        let mut bench = working();
        bench.exited = false;
        bench.is("a", ended(true, Some("exit code 1"), true), 2);
        assert_eq!(bench.run(MINUTE), []);
        let mut bench = Bench::new(Some(Told::default()));
        bench.is("a", ended(true, Some("exit code 1"), true), 2);
        assert_eq!(bench.restarts(61 * MINUTE).run(MINUTE), []);
    }

    #[test]
    fn an_agent_that_is_gone_waits_for_nobody() {
        let mut bench = working();
        bench.is("a", Doing::NeedsInput, 2);
        bench.run(MINUTE);
        bench.agents.clear();
        bench.run(100);
        assert!(!bench.decider.still_waits("a", "1.turn.2"));
        assert_eq!(*bench.decider.told(), Told::default(), "and nothing is kept of it");
    }
}
