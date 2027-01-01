//! Deciding when an agent deserves the user's attention: which
//! notifications to post and withdraw, when to play a sound, and what the
//! Dock badge says.
//!
//! What each agent is doing comes from outside (herdr-core holds it); this
//! module only watches the changes. It owns no timers and does nothing
//! itself: each call returns the [`Effect`]s to carry out, and
//! [`Attention::next_due`] says when to call [`Attention::tick`] next.
//! Times are milliseconds on any steady clock.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::config::ResolvedNotificationsConfig;

/// What an agent is doing, most urgent first: the order the lists of
/// agents are sorted in. One dot for several agents goes by `summary`
/// instead, which puts `Working` before `DoneUnseen` for an agent whose
/// `Working` can be believed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Activity {
    /// Waiting on the user: a permission prompt or a question.
    NeedsInput,
    /// Finished a turn the user has not looked at yet.
    DoneUnseen,
    Working,
    Idle,
}

impl Activity {
    /// Whether the agent is waiting for the user.
    pub fn is_waiting(self) -> bool {
        matches!(self, Activity::NeedsInput | Activity::DoneUnseen)
    }

    /// One activity for several agents, as a worktree's dot shows it: a
    /// question from any of them comes first, then any still working, and
    /// only when none is does a finished turn show. `None` with no agents.
    ///
    /// Each activity comes with whether its agent says when it needs the
    /// user (`reports_needing_input`). One that cannot may be stopped at a
    /// prompt while it says it is working, so its `Working` does not hide
    /// another agent's finished turn.
    pub fn summary(activities: impl IntoIterator<Item = (Activity, bool)>) -> Option<Activity> {
        activities
            .into_iter()
            .min_by_key(|(activity, asks)| match activity {
                Activity::NeedsInput => 0,
                Activity::Working if *asks => 1,
                Activity::DoneUnseen => 2,
                Activity::Working => 3,
                Activity::Idle => 4,
            })
            .map(|(activity, _)| activity)
    }
}

/// Whether an agent of this kind reports that it is waiting on the user: a
/// permission prompt or a question. Claude, Codex, and Mistral Vibe do.
/// Antigravity has no hook for it and stays "working" at a prompt, and Pi
/// reports no turns.
pub fn reports_needing_input(kind: &str) -> bool {
    matches!(kind, "claude" | "codex" | "vibe")
}

impl Activity {
    /// What an agent is doing, from the status word it last reported
    /// (idle, working, done, blocked or error), the turns it has finished
    /// and the turn the user last looked at. `None` when it reports
    /// nothing, as a plain shell does. The app's dots and the companion
    /// daemon both decide this way.
    pub fn from_report(state: Option<&str>, turn: u64, seen_turn: u64) -> Option<Activity> {
        Some(match state? {
            "blocked" => Activity::NeedsInput,
            "working" => Activity::Working,
            _ if turn > seen_turn => Activity::DoneUnseen,
            _ => Activity::Idle,
        })
    }
}

/// Who a terminal's agent is, for the text of a notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subject {
    pub worktree_path: String,
    pub worktree_name: Option<String>,
    /// The tab kind: claude, codex, pi, antigravity, shell.
    pub kind: String,
    /// The tab's label, if the user gave it one.
    pub label: Option<String>,
    /// Whether Tempest notifies when this terminal's agent finishes a turn.
    /// `false` suppresses completion banners, sounds, OSC 9/99 notifications,
    /// and completion badge counts, while permission prompts (`NeedsInput`)
    /// still notify.
    pub notify_on_complete: bool,
}

impl Default for Subject {
    fn default() -> Self {
        Self {
            worktree_path: String::new(),
            worktree_name: None,
            kind: String::new(),
            label: None,
            notify_on_complete: true,
        }
    }
}

impl Subject {
    pub fn worktree_display(&self) -> String {
        self.worktree_name.clone().unwrap_or_else(|| {
            self.worktree_path.rsplit('/').find(|part| !part.is_empty()).unwrap_or("Tempest").into()
        })
    }

    pub fn agent_display(&self) -> String {
        if let Some(label) = self.label.as_deref().map(str::trim).filter(|label| !label.is_empty())
        {
            return label.to_owned();
        }
        match self.kind.as_str() {
            "claude" => "Claude",
            "codex" => "Codex",
            "antigravity" => "Antigravity",
            "vibe" => "Mistral Vibe",
            "pi" => "Pi",
            _ => "Agent",
        }
        .to_owned()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notification {
    /// Stable per terminal, so a newer one replaces the older.
    pub identifier: String,
    pub title: String,
    pub body: String,
    pub worktree_path: String,
    pub terminal_id: Option<String>,
}

/// Something for the caller to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    Notify(Notification),
    /// Take back a notification that no longer applies.
    Withdraw(String),
    /// Play the named system sound.
    Sound(String),
    /// Set the Dock badge; empty clears it.
    Badge(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Waiting {
    NeedsInput,
    Done,
}

impl Waiting {
    fn activity(self) -> Activity {
        match self {
            Waiting::NeedsInput => Activity::NeedsInput,
            Waiting::Done => Activity::DoneUnseen,
        }
    }
}

/// One agent in the list of those waiting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitingAgent {
    pub terminal_id: String,
    pub subject: Subject,
    pub state: Activity,
    /// When it entered this state.
    pub since: u64,
}

#[derive(Clone, Debug)]
struct Record {
    subject: Subject,
    state: Activity,
    since: u64,
    turn_started: Option<u64>,
    /// The waiting state already announced during this wait.
    notified: Option<Waiting>,
    /// The notification on screen for this terminal, if any.
    delivered: Option<String>,
}

impl Record {
    /// Whether this agent's current state asks for the user's attention:
    /// always when it needs input, and when it finished a turn unless
    /// completion notifications were suppressed for this session.
    fn wants_attention(&self) -> bool {
        match self.state {
            Activity::NeedsInput => true,
            Activity::DoneUnseen => self.subject.notify_on_complete,
            Activity::Working | Activity::Idle => false,
        }
    }
}

/// A banner already present in the system notification centre at startup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveredBanner {
    pub identifier: String,
    pub body: Option<String>,
}

impl DeliveredBanner {
    pub fn new(identifier: impl Into<String>, body: Option<String>) -> Self {
        Self { identifier: identifier.into(), body }
    }
}

/// Body text for a permission-prompt notification.
pub const BODY_NEEDS_INPUT: &str = "Waiting for your input";
/// Body text for a turn-finished notification.
pub const BODY_TURN_FINISHED: &str = "Finished its turn";
/// Maximum OSC 9/99 banners tracked per terminal before evicting the oldest.
pub const MAX_OSC_DELIVERED_PER_TERMINAL: usize = 64;

/// Bounded, O(1)-membership FIFO queue of OSC 9/99 banner identifiers for one terminal.
#[derive(Clone, Debug, Default)]
struct OscDelivered {
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl OscDelivered {
    fn contains(&self, id: &str) -> bool {
        self.set.contains(id)
    }

    /// Insert `id` if absent, returning the oldest identifier if capacity was exceeded.
    fn insert(&mut self, id: String) -> Option<String> {
        if !self.set.insert(id.clone()) {
            return None;
        }
        self.order.push_back(id);
        if self.order.len() > MAX_OSC_DELIVERED_PER_TERMINAL {
            let evicted = self.order.pop_front()?;
            self.set.remove(&evicted);
            return Some(evicted);
        }
        None
    }

    fn drain(self) -> impl Iterator<Item = String> {
        self.order.into_iter()
    }
}

/// A permission prompt is announced after this long, in case it is
/// answered or superseded at once.
pub const NEEDS_INPUT_DEBOUNCE_MS: u64 = 500;
/// A finished turn is announced after this long, in case another starts.
pub const TURN_FINISHED_DEBOUNCE_MS: u64 = 1500;
/// A turn shorter than this ends without a notification.
pub const MIN_TURN_FOR_NOTIFICATION_MS: u64 = 3000;
/// Sounds are at least this far apart.
pub const SOUND_COOLDOWN_MS: u64 = 2000;

#[derive(Default)]
pub struct Attention {
    records: HashMap<String, Record>,
    /// Notifications waiting out their debounce: what for, and when due.
    pending: HashMap<String, (Waiting, u64)>,
    /// OSC 9/99 banners currently on screen, by terminal id.
    osc_delivered: HashMap<String, OscDelivered>,
    /// Terminals seen or closed while startup notification reconciliation was
    /// still in flight, so their pre-restart leftovers are withdrawn even if
    /// the user has already switched away by the time the query returns.
    dismissed_before_reconcile: HashSet<String>,
    startup_reconciled: bool,
    window_focused: bool,
    visible: HashSet<String>,
    last_sound: Option<u64>,
    last_badge: String,
    osc_count: u64,
}

impl Attention {
    pub fn new() -> Self {
        Self { window_focused: true, ..Default::default() }
    }

    /// Whether the user can see this terminal right now.
    pub fn is_looking_at(&self, terminal_id: &str) -> bool {
        self.window_focused && self.visible.contains(terminal_id)
    }

    pub fn state(&self, terminal_id: &str) -> Option<Activity> {
        self.records.get(terminal_id).map(|record| record.state)
    }

    /// When [`Attention::tick`] next has something to do.
    pub fn next_due(&self) -> Option<u64> {
        self.pending.values().map(|(_, due)| *due).min()
    }

    /// The agents doing or wanting something: those needing input first,
    /// then those finished and unseen, then those working; within each,
    /// the longest in that state first. Idle agents are left out.
    pub fn active(&self) -> Vec<WaitingAgent> {
        let mut active: Vec<WaitingAgent> = self
            .records
            .iter()
            .filter(|(_, record)| record.state != Activity::Idle)
            .map(|(id, record)| WaitingAgent {
                terminal_id: id.clone(),
                subject: record.subject.clone(),
                state: record.state,
                since: record.since,
            })
            .collect();
        active.sort_by(|a, b| {
            (a.state, a.since, &a.terminal_id).cmp(&(b.state, b.since, &b.terminal_id))
        });
        active
    }

    /// The agents waiting for the user: those needing input first, then
    /// the longest-waiting. Excludes finished turns on sessions launched with
    /// completion notifications suppressed (`notify_on_complete = false`).
    pub fn waiting(&self) -> Vec<WaitingAgent> {
        let mut waiting: Vec<WaitingAgent> = self
            .records
            .iter()
            .filter(|(_, record)| record.wants_attention())
            .map(|(id, record)| WaitingAgent {
                terminal_id: id.clone(),
                subject: record.subject.clone(),
                state: record.state,
                since: record.since,
            })
            .collect();
        waiting.sort_by(|a, b| {
            (a.state, a.since, &a.terminal_id).cmp(&(b.state, b.since, &b.terminal_id))
        });
        waiting
    }

    fn withdraw(record: &mut Record, effects: &mut Vec<Effect>) {
        if let Some(identifier) = record.delivered.take() {
            effects.push(Effect::Withdraw(identifier));
        }
    }

    fn withdraw_osc(&mut self, terminal_id: &str, effects: &mut Vec<Effect>) {
        if let Some(identifiers) = self.osc_delivered.remove(terminal_id) {
            for identifier in identifiers.drain() {
                effects.push(Effect::Withdraw(identifier));
            }
        }
    }

    /// Remember an OSC 9/99 banner posted for `terminal_id` so it is
    /// withdrawn once the tab is seen or closed. Returns a `Withdraw` effect
    /// for the oldest banner if the per-terminal cap was exceeded.
    pub fn record_osc_delivered(
        &mut self,
        terminal_id: &str,
        identifier: String,
    ) -> Option<Effect> {
        self.osc_delivered
            .entry(terminal_id.to_owned())
            .or_default()
            .insert(identifier)
            .map(Effect::Withdraw)
    }

    fn badge(&mut self, config: &ResolvedNotificationsConfig, effects: &mut Vec<Effect>) {
        let count = self
            .records
            .values()
            .filter(|record| record.wants_attention())
            .filter(|record| !config.muted_worktree_paths.contains(&record.subject.worktree_path))
            .count();
        let badge =
            if config.show_dock_badge && count > 0 { count.to_string() } else { String::new() };
        if badge != self.last_badge {
            self.last_badge = badge.clone();
            effects.push(Effect::Badge(badge));
        }
    }

    /// Record what a terminal's agent is doing now. `None` means it reports
    /// no agent activity (for example a plain shell or Pi), which clears any
    /// agent record while keeping any live OSC 9/99 banners until the tab is
    /// seen or closed.
    pub fn observe(
        &mut self,
        terminal_id: &str,
        subject: Subject,
        state: Option<Activity>,
        now: u64,
        config: &ResolvedNotificationsConfig,
    ) -> Vec<Effect> {
        let Some(mut state) = state else {
            let mut effects = Vec::new();
            self.pending.remove(terminal_id);
            if let Some(mut record) = self.records.remove(terminal_id) {
                Self::withdraw(&mut record, &mut effects);
            }
            self.badge(config, &mut effects);
            return effects;
        };
        let mut effects = Vec::new();
        let looking = self.is_looking_at(terminal_id);
        // Finished in front of the user: there is nothing unseen about it.
        if state == Activity::DoneUnseen && looking {
            state = Activity::Idle;
        }
        let previous = self.records.get(terminal_id).cloned();
        let was = previous.as_ref().map(|record| record.state);
        let mut record = previous.unwrap_or(Record {
            subject: subject.clone(),
            state,
            since: now,
            turn_started: None,
            notified: None,
            delivered: None,
        });
        record.subject = subject;
        if !record.subject.notify_on_complete
            && self.pending.get(terminal_id).is_some_and(|(kind, _)| *kind == Waiting::Done)
        {
            self.pending.remove(terminal_id);
        }
        if was != Some(state) {
            record.state = state;
            record.since = now;
            match state {
                Activity::NeedsInput => {
                    if self.pending.get(terminal_id).is_some_and(|(kind, _)| *kind == Waiting::Done)
                    {
                        self.pending.remove(terminal_id);
                    }
                    record.turn_started = record.turn_started.or(Some(now));
                    if !looking && record.notified != Some(Waiting::NeedsInput) {
                        self.pending.insert(
                            terminal_id.to_owned(),
                            (Waiting::NeedsInput, now + NEEDS_INPUT_DEBOUNCE_MS),
                        );
                    }
                }
                Activity::Working => {
                    self.pending.remove(terminal_id);
                    Self::withdraw(&mut record, &mut effects);
                    let fresh_turn = !matches!(was, Some(Activity::NeedsInput));
                    if fresh_turn || record.turn_started.is_none() {
                        record.turn_started = Some(now);
                    }
                    record.notified = None;
                }
                Activity::DoneUnseen => {
                    self.pending.remove(terminal_id);
                    if was == Some(Activity::NeedsInput) {
                        Self::withdraw(&mut record, &mut effects);
                    }
                    let turn = record.turn_started.take();
                    match was {
                        // Found already finished, at launch: it was
                        // announced, if at all, by an earlier run.
                        None | Some(Activity::Idle) => record.notified = Some(Waiting::Done),
                        _ => {
                            record.notified = None;
                            let long_enough = turn.is_none_or(|start| {
                                now.saturating_sub(start) >= MIN_TURN_FOR_NOTIFICATION_MS
                            });
                            if long_enough && record.subject.notify_on_complete {
                                self.pending.insert(
                                    terminal_id.to_owned(),
                                    (Waiting::Done, now + TURN_FINISHED_DEBOUNCE_MS),
                                );
                            }
                        }
                    }
                }
                Activity::Idle => {
                    self.pending.remove(terminal_id);
                    Self::withdraw(&mut record, &mut effects);
                    record.turn_started = None;
                    record.notified = None;
                }
            }
        }
        self.records.insert(terminal_id.to_owned(), record);
        self.badge(config, &mut effects);
        effects
    }

    /// Correct what was assumed of an agent that was already waiting when it
    /// was first observed, for a caller that keeps count across its own
    /// restarts (the phone daemon does). `announced` says whether this wait
    /// was announced by an earlier run; one that was not is announced after
    /// the usual wait.
    pub fn found_waiting(&mut self, terminal_id: &str, announced: bool, now: u64) {
        let Some(record) = self.records.get_mut(terminal_id) else {
            return;
        };
        let (kind, wait) = match record.state {
            Activity::NeedsInput => (Waiting::NeedsInput, NEEDS_INPUT_DEBOUNCE_MS),
            Activity::DoneUnseen => (Waiting::Done, TURN_FINISHED_DEBOUNCE_MS),
            Activity::Working | Activity::Idle => return,
        };
        if announced {
            record.notified = Some(kind);
            self.pending.remove(terminal_id);
        } else {
            record.notified = None;
            self.pending.insert(terminal_id.to_owned(), (kind, now + wait));
        }
    }

    /// Whether an announcement about this terminal is waiting to be due.
    pub fn is_pending(&self, terminal_id: &str) -> bool {
        self.pending.contains_key(terminal_id)
    }

    /// A terminal ended or its tab closed.
    pub fn forget(
        &mut self,
        terminal_id: &str,
        config: &ResolvedNotificationsConfig,
    ) -> Vec<Effect> {
        if !self.startup_reconciled {
            self.dismissed_before_reconcile.insert(terminal_id.to_owned());
        }
        let mut effects = Vec::new();
        self.pending.remove(terminal_id);
        if let Some(mut record) = self.records.remove(terminal_id) {
            Self::withdraw(&mut record, &mut effects);
        }
        self.withdraw_osc(terminal_id, &mut effects);
        self.badge(config, &mut effects);
        effects
    }

    /// Forget every terminal not in `alive`.
    pub fn retain(
        &mut self,
        alive: &HashSet<String>,
        config: &ResolvedNotificationsConfig,
    ) -> Vec<Effect> {
        let mut gone: Vec<String> = self
            .records
            .keys()
            .chain(self.osc_delivered.keys())
            .filter(|id| !alive.contains(*id))
            .cloned()
            .collect();
        gone.sort();
        gone.dedup();
        gone.iter().flat_map(|id| self.forget(id, config)).collect()
    }

    fn see_terminal(&mut self, terminal_id: &str, now: u64, effects: &mut Vec<Effect>) {
        if !self.startup_reconciled {
            self.dismissed_before_reconcile.insert(terminal_id.to_owned());
        }
        self.pending.remove(terminal_id);
        if let Some(record) = self.records.get_mut(terminal_id) {
            Self::withdraw(record, effects);
            if record.state == Activity::DoneUnseen {
                record.state = Activity::Idle;
                record.since = now;
                record.notified = None;
            }
        }
        self.withdraw_osc(terminal_id, effects);
    }

    /// Explicitly mark one terminal as seen, cancelling any pending
    /// announcement and withdrawing both agent and OSC 9/99 banners.
    pub fn mark_seen(
        &mut self,
        terminal_id: &str,
        now: u64,
        config: &ResolvedNotificationsConfig,
    ) -> Vec<Effect> {
        let mut effects = Vec::new();
        self.see_terminal(terminal_id, now, &mut effects);
        self.badge(config, &mut effects);
        effects
    }

    /// Which terminals are on screen, and whether the window has focus.
    /// What the user is looking at needs no announcing.
    pub fn set_visibility(
        &mut self,
        window_focused: bool,
        visible: impl IntoIterator<Item = String>,
        now: u64,
        config: &ResolvedNotificationsConfig,
    ) -> Vec<Effect> {
        self.window_focused = window_focused;
        self.visible = visible.into_iter().collect();
        let mut effects = Vec::new();
        if !window_focused {
            return effects;
        }
        let mut seen: Vec<String> = self.visible.iter().cloned().collect();
        seen.sort();
        for id in &seen {
            self.see_terminal(id, now, &mut effects);
        }
        self.badge(config, &mut effects);
        effects
    }

    /// Reconcile banners already sitting in the system notification centre
    /// (left over from before a restart) against what is alive and waiting now.
    ///
    /// - Non-terminal banners (such as `tempest-sessions-kept`) are ignored.
    /// - Banners already tracked by this run are left untouched.
    /// - Leftover agent banners are adopted if the agent is alive, still
    ///   waiting, not seen or closed before reconciliation finished, and
    ///   consistent with the current wait (a matching `NeedsInput` banner also
    ///   suppresses the startup debounce so it does not re-announce or replay
    ///   its sound; a stale `NeedsInput` banner for a finished turn is
    ///   withdrawn).
    /// - Leftover OSC 9/99 banners are adopted if their terminal is alive
    ///   and has not been seen or closed; otherwise withdrawn.
    pub fn reconcile_delivered<I>(&mut self, delivered: I, alive: &HashSet<String>) -> Vec<Effect>
    where
        I: IntoIterator<Item = DeliveredBanner>,
    {
        self.startup_reconciled = true;
        let dismissed = std::mem::take(&mut self.dismissed_before_reconcile);
        let mut effects = Vec::new();
        for banner in delivered {
            let DeliveredBanner { identifier, body } = banner;
            match parse_notification(&identifier) {
                Some(NotificationKind::Attention(terminal_id)) => {
                    if self
                        .records
                        .get(terminal_id)
                        .is_some_and(|record| record.delivered.as_deref() == Some(&identifier))
                    {
                        continue;
                    }
                    let unavailable = dismissed.contains(terminal_id)
                        || self.is_looking_at(terminal_id)
                        || !alive.contains(terminal_id);
                    if unavailable {
                        effects.push(Effect::Withdraw(identifier));
                        continue;
                    }
                    match self.records.get_mut(terminal_id) {
                        Some(record) if record.state == Activity::NeedsInput => {
                            if body.as_deref() == Some(BODY_NEEDS_INPUT) {
                                record.notified = Some(Waiting::NeedsInput);
                                self.pending.remove(terminal_id);
                            }
                            record.delivered = Some(identifier);
                        }
                        Some(record) if record.state == Activity::DoneUnseen => {
                            if body.as_deref() == Some(BODY_NEEDS_INPUT)
                                || !record.subject.notify_on_complete
                            {
                                effects.push(Effect::Withdraw(identifier));
                            } else {
                                record.delivered = Some(identifier);
                            }
                        }
                        _ => effects.push(Effect::Withdraw(identifier)),
                    }
                }
                Some(NotificationKind::Osc(terminal_id)) => {
                    if self
                        .osc_delivered
                        .get(terminal_id)
                        .is_some_and(|queue| queue.contains(&identifier))
                    {
                        continue;
                    }
                    if !dismissed.contains(terminal_id)
                        && alive.contains(terminal_id)
                        && !self.is_looking_at(terminal_id)
                    {
                        let terminal_id = terminal_id.to_owned();
                        if let Some(evicted) = self.record_osc_delivered(&terminal_id, identifier) {
                            effects.push(evicted);
                        }
                    } else {
                        effects.push(Effect::Withdraw(identifier));
                    }
                }
                None => {}
            }
        }
        effects
    }

    /// Reconcile banners for process-local terminals (such as Run pane tabs,
    /// whose UUIDs cannot survive an app restart) without completing the full
    /// herdr-core startup reconciliation.
    ///
    /// Banners already tracked by this run or belonging to a live terminal in
    /// `alive` are kept; all other OSC banners passed in are withdrawn.
    pub fn reconcile_ephemeral_osc<I>(&mut self, banners: I, alive: &HashSet<String>) -> Vec<Effect>
    where
        I: IntoIterator<Item = DeliveredBanner>,
    {
        let mut effects = Vec::new();
        for DeliveredBanner { identifier, .. } in banners {
            if let Some(NotificationKind::Osc(terminal_id)) = parse_notification(&identifier) {
                if self
                    .osc_delivered
                    .get(terminal_id)
                    .is_some_and(|queue| queue.contains(&identifier))
                {
                    continue;
                }
                if !alive.contains(terminal_id) {
                    effects.push(Effect::Withdraw(identifier));
                }
            }
        }
        effects
    }

    /// The settings changed: drop what is now silenced or muted, and
    /// recount the badge.
    pub fn config_changed(&mut self, config: &ResolvedNotificationsConfig) -> Vec<Effect> {
        let records = &self.records;
        self.pending.retain(|id, _| {
            !config.silenced
                && records.get(id).is_some_and(|record| {
                    !config.muted_worktree_paths.contains(&record.subject.worktree_path)
                })
        });
        let mut effects = Vec::new();
        self.badge(config, &mut effects);
        effects
    }

    fn sound(&mut self, now: u64, config: &ResolvedNotificationsConfig, effects: &mut Vec<Effect>) {
        if !config.play_sound
            || self.last_sound.is_some_and(|last| now.saturating_sub(last) < SOUND_COOLDOWN_MS)
        {
            return;
        }
        self.last_sound = Some(now);
        effects.push(Effect::Sound(config.sound_name.clone()));
    }

    /// Post the notifications whose debounce has run out.
    pub fn tick(&mut self, now: u64, config: &ResolvedNotificationsConfig) -> Vec<Effect> {
        let mut due: Vec<(String, Waiting)> = self
            .pending
            .iter()
            .filter(|(_, (_, at))| *at <= now)
            .map(|(id, (kind, _))| (id.clone(), *kind))
            .collect();
        due.sort_by(|a, b| a.0.cmp(&b.0));
        let mut effects = Vec::new();
        for (id, kind) in due {
            self.pending.remove(&id);
            let looking = self.is_looking_at(&id);
            let Some(record) = self.records.get_mut(&id) else {
                continue;
            };
            let wanted = match kind {
                Waiting::NeedsInput => config.notify_on_needs_input,
                Waiting::Done => {
                    config.notify_on_turn_finished && record.subject.notify_on_complete
                }
            };
            if record.state != kind.activity()
                || record.notified == Some(kind)
                || looking
                || config.silenced
                || config.muted_worktree_paths.contains(&record.subject.worktree_path)
                || !wanted
            {
                continue;
            }
            let identifier = format!("{ATTENTION_PREFIX}{id}");
            record.notified = Some(kind);
            record.delivered = Some(identifier.clone());
            effects.push(Effect::Notify(Notification {
                identifier,
                title: format!(
                    "{} · {}",
                    record.subject.worktree_display(),
                    record.subject.agent_display()
                ),
                body: match kind {
                    Waiting::NeedsInput => BODY_NEEDS_INPUT,
                    Waiting::Done => BODY_TURN_FINISHED,
                }
                .to_owned(),
                worktree_path: record.subject.worktree_path.clone(),
                terminal_id: Some(id),
            }));
            self.sound(now, config, &mut effects);
        }
        effects
    }

    /// A fresh identifier for a notification a program in a terminal asked
    /// for: each is a banner of its own, but still says which terminal.
    pub fn terminal_notification_identifier(&mut self, terminal_id: &str, now: u64) -> String {
        self.osc_count += 1;
        format!("{OSC_PREFIX}{terminal_id}-{now}-{}", self.osc_count)
    }

    /// A program in a terminal asked for a notification (OSC 9 or 99).
    /// Agents whose hooks already drive notifications are not allowed a
    /// second banner for the same thing; `hooks_active` says whether this
    /// terminal's agent reports through hooks.
    pub fn terminal_notification(
        &mut self,
        terminal_id: &str,
        subject: &Subject,
        hooks_active: bool,
        (title, body): (&str, Option<&str>),
        now: u64,
        config: &ResolvedNotificationsConfig,
    ) -> Vec<Effect> {
        let covered = match subject.kind.as_str() {
            "claude" => true,
            "codex" | "antigravity" | "vibe" => hooks_active,
            _ => false,
        };
        if covered
            || !subject.notify_on_complete
            || config.silenced
            || config.muted_worktree_paths.contains(&subject.worktree_path)
        {
            return Vec::new();
        }
        let identifier = self.terminal_notification_identifier(terminal_id, now);
        let mut effects = Vec::new();
        if let Some(evicted) = self.record_osc_delivered(terminal_id, identifier.clone()) {
            effects.push(evicted);
        }
        effects.push(Effect::Notify(Notification {
            identifier,
            title: if title.is_empty() { "Terminal notification".into() } else { title.to_owned() },
            body: body.unwrap_or_default().to_owned(),
            worktree_path: subject.worktree_path.clone(),
            terminal_id: Some(terminal_id.to_owned()),
        }));
        self.sound(now, config, &mut effects);
        effects
    }

    /// A background (`NotifyOnly`) script finished.
    ///
    /// When `keep_tab` is `true` (e.g. the script failed and its Run tab stays
    /// open for inspection), the banner is tracked under `terminal_id` so
    /// clicking it opens that tab and viewing or closing the tab withdraws it.
    /// When `keep_tab` is `false` (the script succeeded and its tab closes at
    /// once), a standalone identifier is used so closing the tab does not
    /// withdraw the completion notification.
    pub fn script_notification(
        &mut self,
        terminal_id: &str,
        subject: &Subject,
        body: &str,
        keep_tab: bool,
        now: u64,
        config: &ResolvedNotificationsConfig,
    ) -> Vec<Effect> {
        if config.silenced || config.muted_worktree_paths.contains(&subject.worktree_path) {
            return Vec::new();
        }
        let mut effects = Vec::new();
        let (identifier, linked_terminal) = if keep_tab {
            let identifier = self.terminal_notification_identifier(terminal_id, now);
            if let Some(evicted) = self.record_osc_delivered(terminal_id, identifier.clone()) {
                effects.push(evicted);
            }
            (identifier, Some(terminal_id.to_owned()))
        } else {
            self.osc_count += 1;
            (format!("{SCRIPT_PREFIX}{terminal_id}-{now}-{}", self.osc_count), None)
        };
        effects.push(Effect::Notify(Notification {
            identifier,
            title: format!("{} · {}", subject.worktree_display(), subject.agent_display()),
            body: body.to_owned(),
            worktree_path: subject.worktree_path.clone(),
            terminal_id: linked_terminal,
        }));
        self.sound(now, config, &mut effects);
        effects
    }
}

const ATTENTION_PREFIX: &str = "tempest-attention-";
const OSC_PREFIX: &str = "tempest-osc-";
const SCRIPT_PREFIX: &str = "tempest-script-";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NotificationKind<'a> {
    Attention(&'a str),
    Osc(&'a str),
}

fn parse_notification(identifier: &str) -> Option<NotificationKind<'_>> {
    if let Some(id) = identifier.strip_prefix(ATTENTION_PREFIX) {
        return (!id.is_empty()).then_some(NotificationKind::Attention(id));
    }
    // `{terminal}-{now}-{count}`: the last two parts are numbers, and the
    // terminal id may itself hold dashes.
    let rest = identifier.strip_prefix(OSC_PREFIX)?;
    let mut parts = rest.rsplitn(3, '-');
    let count = parts.next()?;
    let now = parts.next()?;
    let id = parts.next()?;
    let numeric = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    (numeric(count) && numeric(now) && !id.is_empty()).then_some(NotificationKind::Osc(id))
}

/// The terminal a notification posted by [`Attention`] is about, from its
/// identifier, so that clicking the banner can bring that tab forward.
pub fn notification_terminal(identifier: &str) -> Option<&str> {
    match parse_notification(identifier)? {
        NotificationKind::Attention(id) | NotificationKind::Osc(id) => Some(id),
    }
}

/// What quitting would interrupt, as a sentence fragment: "2 agents are
/// working and 1 terminal is running a command". Empty when nothing is busy.
pub fn describe_busy(agents: usize, commands: usize) -> String {
    let count =
        |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let mut parts = Vec::new();
    if agents > 0 {
        parts.push(count(agents, "agent is working", "agents are working"));
    }
    if commands > 0 {
        parts.push(count(
            commands,
            "terminal is running a command",
            "terminals are running a command",
        ));
    }
    parts.join(" and ")
}

/// How long ago, in the fewest words: `42s`, `5m`, `3h`, `2d`.
pub fn elapsed(since: u64, now: u64) -> String {
    let seconds = now.saturating_sub(since) / 1000;
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86_400 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86_400),
    }
}

/// Whether typed input answers a permission prompt: Enter, Ctrl+C, Esc,
/// or one of the single-key choices. Terminal protocol replies (focus
/// reports, mouse events, arrows) do not count.
pub fn answers_a_prompt(input: &str) -> bool {
    input.contains(['\r', '\n', '\x03'])
        || matches!(input, "\x1b" | "1" | "2" | "3" | "y" | "Y" | "n" | "N")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::NotificationsConfig;
    use Activity::{DoneUnseen, Idle, NeedsInput, Working};

    #[test]
    fn several_agents_show_as_working_until_all_are_done() {
        let asking = |activities: &[Activity]| {
            Activity::summary(activities.iter().map(|activity| (*activity, true)))
        };
        assert_eq!(asking(&[]), None);
        assert_eq!(asking(&[DoneUnseen, Working, Idle]), Some(Working));
        assert_eq!(asking(&[Working, NeedsInput, DoneUnseen]), Some(NeedsInput));
        assert_eq!(asking(&[DoneUnseen, Idle]), Some(DoneUnseen));
        assert_eq!(asking(&[Idle, Idle]), Some(Idle));
    }

    #[test]
    fn an_agent_that_cannot_ask_does_not_hide_a_finished_turn_by_working() {
        assert!(reports_needing_input("claude") && reports_needing_input("codex"));
        assert!(!reports_needing_input("antigravity") && !reports_needing_input("pi"));
        // It may be stopped at a prompt, so the finished turn still shows.
        assert_eq!(Activity::summary([(Working, false), (DoneUnseen, true)]), Some(DoneUnseen));
        assert_eq!(Activity::summary([(Working, false), (DoneUnseen, false)]), Some(DoneUnseen));
        // With nothing finished it is still working, and a question still wins.
        assert_eq!(Activity::summary([(Working, false), (Idle, true)]), Some(Working));
        assert_eq!(Activity::summary([(Working, false), (NeedsInput, true)]), Some(NeedsInput));
        assert_eq!(
            Activity::summary([(Working, false), (Working, true), (DoneUnseen, true)]),
            Some(Working)
        );
    }

    #[test]
    fn a_reported_status_and_its_turns_say_what_an_agent_is_doing() {
        assert_eq!(Activity::from_report(None, 3, 0), None);
        assert_eq!(Activity::from_report(Some("blocked"), 3, 0), Some(NeedsInput));
        assert_eq!(Activity::from_report(Some("working"), 3, 0), Some(Working));
        assert_eq!(Activity::from_report(Some("idle"), 3, 2), Some(DoneUnseen));
        assert_eq!(Activity::from_report(Some("done"), 3, 3), Some(Idle));
        assert_eq!(Activity::from_report(Some("error"), 0, 0), Some(Idle));
    }

    #[test]
    fn notifications_name_their_terminal() {
        assert_eq!(notification_terminal("tempest-attention-t1"), Some("t1"));
        let id = "6f1c-42ab-9e";
        assert_eq!(notification_terminal(&format!("tempest-attention-{id}")), Some(id));
        let mut attention = Attention::new();
        let osc = attention.terminal_notification_identifier(id, 1234);
        assert_eq!(notification_terminal(&osc), Some(id));
        assert_ne!(osc, attention.terminal_notification_identifier(id, 1234));
        for other in ["tempest-attention-", "tempest-osc-t1-5", "tempest-osc--5-1", "tempest", ""] {
            assert_eq!(notification_terminal(other), None, "{other}");
        }
        assert_eq!(notification_terminal("tempest-osc-t1-x-1"), None);
    }

    fn config() -> ResolvedNotificationsConfig {
        NotificationsConfig::resolve(None)
    }

    fn subject() -> Subject {
        Subject {
            worktree_path: "/ws/app".into(),
            worktree_name: Some("app".into()),
            kind: "claude".into(),
            label: None,
            notify_on_complete: true,
        }
    }

    /// An unfocused window with one agent that has been working since `0`.
    fn working() -> Attention {
        let mut attention = Attention::new();
        attention.set_visibility(false, [], 0, &config());
        assert_eq!(attention.observe("t1", subject(), Some(Working), 0, &config()), []);
        attention
    }

    fn notification(effects: &[Effect]) -> Option<&Notification> {
        effects.iter().find_map(|effect| match effect {
            Effect::Notify(notification) => Some(notification),
            _ => None,
        })
    }

    #[test]
    fn a_permission_prompt_is_announced_after_its_debounce() {
        let mut attention = working();
        let effects = attention.observe("t1", subject(), Some(NeedsInput), 1000, &config());
        assert_eq!(effects, [Effect::Badge("1".into())]);
        assert_eq!(attention.next_due(), Some(1500));
        assert_eq!(attention.tick(1499, &config()), []);

        let effects = attention.tick(1500, &config());
        let posted = notification(&effects).unwrap();
        assert_eq!(posted.title, "app · Claude");
        assert_eq!(posted.body, "Waiting for your input");
        assert_eq!(posted.identifier, "tempest-attention-t1");
        assert_eq!(posted.terminal_id.as_deref(), Some("t1"));
        assert_eq!(attention.next_due(), None);

        // Answered: the banner is taken back and the badge cleared.
        let effects = attention.observe("t1", subject(), Some(Working), 2000, &config());
        assert_eq!(
            effects,
            [Effect::Withdraw("tempest-attention-t1".into()), Effect::Badge("".into())]
        );
    }

    #[test]
    fn a_caller_that_remembers_says_what_was_announced_before_it_started() {
        for (state, debounce) in
            [(NeedsInput, NEEDS_INPUT_DEBOUNCE_MS), (DoneUnseen, TURN_FINISHED_DEBOUNCE_MS)]
        {
            let mut attention = Attention::new();
            attention.observe("t1", subject(), Some(state), 0, &config());
            attention.found_waiting("t1", true, 0);
            assert!(!attention.is_pending("t1"));
            assert_eq!(attention.tick(60_000, &config()), []);

            let mut attention = Attention::new();
            attention.observe("t1", subject(), Some(state), 0, &config());
            attention.found_waiting("t1", false, 0);
            assert!(attention.is_pending("t1"));
            assert_eq!(attention.tick(debounce - 1, &config()), []);
            let effects = attention.tick(debounce, &config());
            assert!(matches!(effects.as_slice(), [Effect::Notify(_), ..]), "{effects:?}");
        }
        // Nothing to say of one that is at work, or of none at all.
        let mut attention = Attention::new();
        attention.observe("t1", subject(), Some(Working), 0, &config());
        attention.found_waiting("t1", false, 0);
        attention.found_waiting("t2", false, 0);
        assert_eq!(attention.next_due(), None);
    }

    #[test]
    fn a_prompt_answered_within_the_debounce_is_never_announced() {
        let mut attention = working();
        attention.observe("t1", subject(), Some(NeedsInput), 1000, &config());
        attention.observe("t1", subject(), Some(Working), 1200, &config());
        assert_eq!(attention.next_due(), None);
        assert_eq!(attention.tick(5000, &config()), []);
    }

    #[test]
    fn a_finished_turn_is_announced_unless_it_was_short() {
        let mut attention = working();
        let effects = attention.observe("t1", subject(), Some(DoneUnseen), 4000, &config());
        assert_eq!(effects, [Effect::Badge("1".into())]);
        assert_eq!(attention.next_due(), Some(5500));
        let effects = attention.tick(5500, &config());
        assert_eq!(notification(&effects).unwrap().body, "Finished its turn");

        // A turn under three seconds still counts as unseen, quietly.
        let mut attention = working();
        attention.observe("t1", subject(), Some(DoneUnseen), 2999, &config());
        assert_eq!(attention.state("t1"), Some(DoneUnseen));
        assert_eq!(attention.next_due(), None);
    }

    #[test]
    fn a_new_turn_cancels_the_announcement_of_the_last() {
        let mut attention = working();
        attention.observe("t1", subject(), Some(DoneUnseen), 4000, &config());
        attention.observe("t1", subject(), Some(Working), 4500, &config());
        assert_eq!(attention.tick(10_000, &config()), []);
        // And the new turn is timed from its own start.
        attention.observe("t1", subject(), Some(DoneUnseen), 5000, &config());
        assert_eq!(attention.next_due(), None, "half a second is a short turn");
    }

    #[test]
    fn a_turn_is_timed_across_a_permission_prompt() {
        let mut attention = working();
        attention.observe("t1", subject(), Some(NeedsInput), 2000, &config());
        attention.observe("t1", subject(), Some(Working), 2100, &config());
        attention.observe("t1", subject(), Some(DoneUnseen), 3500, &config());
        assert_eq!(attention.next_due(), Some(5000), "3.5 s since the turn began at 0");
    }

    #[test]
    fn nothing_is_announced_for_what_the_user_is_looking_at() {
        let mut attention = Attention::new();
        attention.set_visibility(true, ["t1".to_owned()], 0, &config());
        attention.observe("t1", subject(), Some(Working), 0, &config());
        assert_eq!(
            attention.observe("t1", subject(), Some(NeedsInput), 1000, &config()),
            [Effect::Badge("1".into())]
        );
        assert_eq!(attention.next_due(), None);
        attention.observe("t1", subject(), Some(Working), 2000, &config());
        // A turn that ends on screen is simply idle.
        attention.observe("t1", subject(), Some(DoneUnseen), 9000, &config());
        assert_eq!(attention.state("t1"), Some(Idle));
        assert_eq!(attention.next_due(), None);

        // In view but with the window in the background, it is announced.
        attention.set_visibility(false, ["t1".to_owned()], 9000, &config());
        attention.observe("t1", subject(), Some(Working), 10_000, &config());
        attention.observe("t1", subject(), Some(DoneUnseen), 20_000, &config());
        assert_eq!(attention.next_due(), Some(21_500));
    }

    #[test]
    fn looking_at_a_terminal_withdraws_its_banner_and_marks_it_seen() {
        let mut attention = working();
        attention.observe("t1", subject(), Some(DoneUnseen), 4000, &config());
        attention.tick(5500, &config());
        let effects = attention.set_visibility(true, ["t1".to_owned()], 6000, &config());
        assert_eq!(
            effects,
            [Effect::Withdraw("tempest-attention-t1".into()), Effect::Badge("".into())]
        );
        assert_eq!(attention.state("t1"), Some(Idle));

        // Coming to look before the debounce runs out cancels it.
        let mut attention = working();
        attention.observe("t1", subject(), Some(NeedsInput), 1000, &config());
        attention.set_visibility(true, ["t1".to_owned()], 1100, &config());
        assert_eq!(attention.tick(2000, &config()), []);
        assert_eq!(attention.state("t1"), Some(NeedsInput), "still needs an answer");
    }

    #[test]
    fn a_turn_found_finished_at_launch_is_unseen_but_not_announced() {
        let mut attention = Attention::new();
        attention.set_visibility(false, [], 0, &config());
        let effects = attention.observe("t1", subject(), Some(DoneUnseen), 0, &config());
        assert_eq!(effects, [Effect::Badge("1".into())]);
        assert_eq!(attention.next_due(), None);
        // A prompt found waiting is announced: it still needs an answer.
        attention.observe("t2", subject(), Some(NeedsInput), 0, &config());
        assert_eq!(attention.next_due(), Some(NEEDS_INPUT_DEBOUNCE_MS));
    }

    #[test]
    fn each_wait_is_announced_once() {
        let mut attention = working();
        attention.observe("t1", subject(), Some(NeedsInput), 1000, &config());
        assert!(notification(&attention.tick(1500, &config())).is_some());
        // The same state reported again changes nothing.
        assert_eq!(attention.observe("t1", subject(), Some(NeedsInput), 3000, &config()), []);
        assert_eq!(attention.next_due(), None);
    }

    #[test]
    fn settings_silence_mute_and_select_what_is_announced() {
        let fire = |config: &ResolvedNotificationsConfig, state| {
            let mut attention = working();
            attention.observe("t1", subject(), Some(state), 4000, config);
            notification(&attention.tick(9000, config)).cloned()
        };
        assert!(fire(&config(), NeedsInput).is_some());
        assert!(
            fire(&ResolvedNotificationsConfig { silenced: true, ..config() }, NeedsInput).is_none()
        );
        let muted = ResolvedNotificationsConfig {
            muted_worktree_paths: vec!["/ws/app".into()],
            ..config()
        };
        assert!(fire(&muted, DoneUnseen).is_none());
        let no_prompts = ResolvedNotificationsConfig { notify_on_needs_input: false, ..config() };
        assert!(fire(&no_prompts, NeedsInput).is_none());
        assert!(fire(&no_prompts, DoneUnseen).is_some());
        let no_turns = ResolvedNotificationsConfig { notify_on_turn_finished: false, ..config() };
        assert!(fire(&no_turns, DoneUnseen).is_none());

        // Muting after the fact drops what was about to be posted.
        let mut attention = working();
        attention.observe("t1", subject(), Some(NeedsInput), 1000, &config());
        assert_eq!(attention.config_changed(&muted), [Effect::Badge("".into())]);
        assert_eq!(attention.next_due(), None);
    }

    #[test]
    fn the_badge_counts_waiting_agents_outside_muted_worktrees() {
        let mut attention = working();
        let other = Subject { worktree_path: "/ws/other".into(), ..subject() };
        attention.observe("t1", subject(), Some(NeedsInput), 1, &config());
        let effects = attention.observe("t2", other.clone(), Some(DoneUnseen), 2, &config());
        assert_eq!(effects, [Effect::Badge("2".into())]);
        assert_eq!(attention.observe("t3", other, Some(Working), 3, &config()), []);

        let muted = ResolvedNotificationsConfig {
            muted_worktree_paths: vec!["/ws/other".into()],
            ..config()
        };
        assert_eq!(attention.config_changed(&muted), [Effect::Badge("1".into())]);
        let hidden = ResolvedNotificationsConfig { show_dock_badge: false, ..config() };
        assert_eq!(attention.config_changed(&hidden), [Effect::Badge("".into())]);
        attention.config_changed(&config());
        assert_eq!(attention.forget("t1", &config()), [Effect::Badge("1".into())]);
        assert_eq!(attention.retain(&HashSet::new(), &config()), [Effect::Badge("".into())]);
    }

    #[test]
    fn sounds_play_when_asked_and_not_too_often() {
        let loud = ResolvedNotificationsConfig { play_sound: true, ..config() };
        let mut attention = working();
        attention.observe("t2", subject(), Some(Working), 0, &loud);
        attention.observe("t1", subject(), Some(NeedsInput), 1000, &loud);
        attention.observe("t2", subject(), Some(NeedsInput), 1100, &loud);
        let effects = attention.tick(1500, &loud);
        assert_eq!(effects.last(), Some(&Effect::Sound("Glass".into())));
        // The second banner, a moment later, is silent.
        let effects = attention.tick(1600, &loud);
        assert!(notification(&effects).is_some());
        assert!(!effects.iter().any(|effect| matches!(effect, Effect::Sound(_))));
        // Without the setting there is no sound at all.
        let mut attention = working();
        attention.observe("t1", subject(), Some(NeedsInput), 1000, &config());
        assert_eq!(attention.tick(1500, &config()).len(), 1);
    }

    #[test]
    fn waiting_agents_are_listed_most_urgent_then_longest_waiting() {
        let mut attention = working();
        for (id, state, at) in
            [("a", DoneUnseen, 10), ("b", NeedsInput, 30), ("c", NeedsInput, 20), ("d", Working, 5)]
        {
            attention.observe(id, subject(), Some(Working), 0, &config());
            attention.observe(id, subject(), Some(state), at, &config());
        }
        let order: Vec<String> =
            attention.waiting().into_iter().map(|agent| agent.terminal_id).collect();
        assert_eq!(order, ["c", "b", "a"]);
        let active: Vec<String> =
            attention.active().into_iter().map(|agent| agent.terminal_id).collect();
        assert_eq!(
            active,
            ["c", "b", "a", "d", "t1"],
            "working agents follow, idle ones are left out"
        );
        attention.observe("t1", subject(), Some(Idle), 50, &config());
        assert_eq!(attention.active().len(), 4);
    }

    #[test]
    fn terminal_notifications_pass_unless_hooks_already_cover_the_agent() {
        let mut attention = Attention::new();
        let of = |kind: &str| Subject { kind: kind.into(), ..subject() };
        let mut post = |kind: &str, hooks: bool, config: &ResolvedNotificationsConfig| {
            attention.terminal_notification(
                "t1",
                &of(kind),
                hooks,
                ("Build done", Some("ok")),
                5,
                config,
            )
        };
        let effects = post("shell", false, &config());
        let posted = notification(&effects).unwrap();
        assert_eq!((posted.title.as_str(), posted.body.as_str()), ("Build done", "ok"));
        assert!(posted.identifier.starts_with("tempest-osc-t1-5-"));
        assert!(post("claude", false, &config()).is_empty());
        assert!(post("codex", true, &config()).is_empty());
        assert!(!post("codex", false, &config()).is_empty());
        assert!(!post("pi", true, &config()).is_empty());
        assert!(
            post("shell", false, &ResolvedNotificationsConfig { silenced: true, ..config() })
                .is_empty()
        );
        let muted = ResolvedNotificationsConfig {
            muted_worktree_paths: vec!["/ws/app".into()],
            ..config()
        };
        assert!(post("shell", false, &muted).is_empty());
    }

    #[test]
    fn osc_banners_are_withdrawn_when_their_tab_is_seen_or_closed() {
        let mut attention = Attention::new();
        let shell = Subject { kind: "shell".into(), ..subject() };
        attention.set_visibility(false, ["shell-1".to_owned()], 0, &config());

        let first = notification(&attention.terminal_notification(
            "shell-1",
            &shell,
            false,
            ("Build", Some("step 1")),
            10,
            &config(),
        ))
        .unwrap()
        .identifier
        .clone();
        let second = notification(&attention.terminal_notification(
            "shell-1",
            &shell,
            false,
            ("Build", Some("step 2")),
            20,
            &config(),
        ))
        .unwrap()
        .identifier
        .clone();
        let other = notification(&attention.terminal_notification(
            "shell-2",
            &shell,
            false,
            ("Tests", None),
            30,
            &config(),
        ))
        .unwrap()
        .identifier
        .clone();

        // Observing no agent activity on a live plain shell keeps its OSC banners.
        assert_eq!(attention.observe("shell-1", shell.clone(), None, 35, &config()), []);
        // Staying unfocused does not withdraw banners even for the visible tab.
        assert_eq!(attention.set_visibility(false, ["shell-1".to_owned()], 40, &config()), []);

        // Focusing the window withdraws every OSC banner for the visible tab, not others.
        assert_eq!(
            attention.set_visibility(true, ["shell-1".to_owned()], 50, &config()),
            [Effect::Withdraw(first), Effect::Withdraw(second)]
        );
        // Looking at it again does not withdraw them a second time.
        assert_eq!(attention.set_visibility(true, ["shell-1".to_owned()], 60, &config()), []);

        // Closing or losing a terminal withdraws its OSC banners too.
        let alive = HashSet::from(["shell-1".to_owned()]);
        assert_eq!(attention.retain(&alive, &config()), [Effect::Withdraw(other)]);

        // Explicit `mark_seen` withdraws both agent and OSC banners for a terminal.
        let third = notification(&attention.terminal_notification(
            "shell-1",
            &shell,
            false,
            ("Done", None),
            70,
            &config(),
        ))
        .unwrap()
        .identifier
        .clone();
        assert_eq!(attention.mark_seen("shell-1", 80, &config()), [Effect::Withdraw(third)]);
    }

    #[test]
    fn leftover_banners_from_before_a_restart_are_reconciled() {
        let mut attention = Attention::new();
        attention.set_visibility(
            true,
            ["seen-agent".to_owned(), "seen-shell".to_owned()],
            0,
            &config(),
        );

        // Populate live agents as launch does from herdr-core's snapshot.
        attention.observe("waiting-done", subject(), Some(DoneUnseen), 0, &config());
        attention.observe("waiting-prompt", subject(), Some(NeedsInput), 0, &config());
        attention.observe("working-agent", subject(), Some(Working), 0, &config());
        attention.observe("seen-agent", subject(), Some(DoneUnseen), 0, &config());

        // Also post one fresh OSC banner from THIS run on the currently visible shell:
        // reconciling startup banners must not withdraw a banner this run just posted.
        let shell = Subject { kind: "shell".into(), ..subject() };
        let fresh_osc = notification(&attention.terminal_notification(
            "seen-shell",
            &shell,
            false,
            ("Just now", None),
            10,
            &config(),
        ))
        .unwrap()
        .identifier
        .clone();

        let alive = HashSet::from([
            "waiting-done".to_owned(),
            "waiting-prompt".to_owned(),
            "working-agent".to_owned(),
            "seen-agent".to_owned(),
            "seen-shell".to_owned(),
            "bg-shell".to_owned(),
        ]);

        let banner =
            |id: &str, body: Option<&str>| DeliveredBanner::new(id, body.map(str::to_owned));
        let delivered = [
            banner("tempest-sessions-kept", None),
            banner("tempest-earlier-sessions", None),
            banner("tempest-attention-dead-agent", Some(BODY_TURN_FINISHED)),
            banner("tempest-attention-working-agent", Some(BODY_TURN_FINISHED)),
            banner("tempest-attention-seen-agent", Some(BODY_TURN_FINISHED)),
            banner("tempest-attention-waiting-done", Some(BODY_TURN_FINISHED)),
            banner("tempest-attention-waiting-prompt", Some(BODY_NEEDS_INPUT)),
            banner("tempest-osc-dead-shell-100-1", Some("ok")),
            banner("tempest-osc-seen-shell-100-1", Some("ok")),
            banner(fresh_osc.as_str(), None),
            banner("tempest-osc-bg-shell-200-1", Some("ok")),
            banner("tempest-osc-bg-shell-200-2", Some("ok")),
        ];

        let effects = attention.reconcile_delivered(delivered, &alive);
        assert_eq!(
            effects,
            [
                Effect::Withdraw("tempest-attention-dead-agent".into()),
                Effect::Withdraw("tempest-attention-working-agent".into()),
                Effect::Withdraw("tempest-attention-seen-agent".into()),
                Effect::Withdraw("tempest-osc-dead-shell-100-1".into()),
                Effect::Withdraw("tempest-osc-seen-shell-100-1".into()),
            ]
        );
        // Matching NeedsInput banner suppressed the startup debounce so it will
        // not re-announce or replay sound 500ms after restart.
        assert_eq!(attention.next_due(), None);
        assert_eq!(
            attention.tick(10_000, &ResolvedNotificationsConfig { play_sound: true, ..config() }),
            []
        );

        // Adopted leftover banners stay until their tab is seen or state changes.
        let effects = attention.set_visibility(true, ["waiting-done".to_owned()], 20, &config());
        assert_eq!(
            effects,
            [Effect::Withdraw("tempest-attention-waiting-done".into()), Effect::Badge("1".into())]
        );

        // Answering or resuming the waiting prompt withdraws its adopted banner.
        let effects = attention.observe("waiting-prompt", subject(), Some(Working), 30, &config());
        assert_eq!(
            effects,
            [Effect::Withdraw("tempest-attention-waiting-prompt".into()), Effect::Badge("".into()),]
        );

        // Switching to the background shell withdraws both adopted OSC banners.
        let effects = attention.set_visibility(true, ["bg-shell".to_owned()], 40, &config());
        assert_eq!(
            effects,
            [
                Effect::Withdraw("tempest-osc-bg-shell-200-1".into()),
                Effect::Withdraw("tempest-osc-bg-shell-200-2".into()),
            ]
        );

        // And the fresh OSC banner from this run is still tracked until seen again / forgotten.
        assert_eq!(attention.forget("seen-shell", &config()), [Effect::Withdraw(fresh_osc)]);
    }

    #[test]
    fn tabs_seen_or_closed_while_reconcile_is_in_flight_still_withdraw_leftovers() {
        let mut attention = Attention::new();
        let shell = Subject { kind: "shell".into(), ..subject() };

        // User focuses `viewed-then-left`, switches away to `other`, and also
        // closes `closed-in-flight` — all BEFORE startup reconciliation returns.
        attention.set_visibility(true, ["viewed-then-left".to_owned()], 10, &config());
        attention.set_visibility(true, ["other".to_owned()], 20, &config());
        attention.forget("closed-in-flight", &config());

        // After switching away, `viewed-then-left` posts a brand-new OSC banner
        // in THIS run; reconciliation must keep the fresh one while withdrawing
        // the old pre-restart banner.
        let fresh = notification(&attention.terminal_notification(
            "viewed-then-left",
            &shell,
            false,
            ("Fresh", None),
            25,
            &config(),
        ))
        .unwrap()
        .identifier
        .clone();

        // Suppose herdr-core hasn't processed the close yet, so all three are in `alive`.
        let alive = HashSet::from([
            "viewed-then-left".to_owned(),
            "closed-in-flight".to_owned(),
            "other".to_owned(),
        ]);
        let effects = attention.reconcile_delivered(
            [
                DeliveredBanner::new("tempest-osc-viewed-then-left-1-1", None),
                DeliveredBanner::new(fresh.as_str(), None),
                DeliveredBanner::new("tempest-osc-closed-in-flight-2-1", None),
            ],
            &alive,
        );
        assert_eq!(
            effects,
            [
                Effect::Withdraw("tempest-osc-viewed-then-left-1-1".into()),
                Effect::Withdraw("tempest-osc-closed-in-flight-2-1".into()),
            ]
        );
        // The fresh banner from this run is still tracked and withdraws when seen.
        assert_eq!(
            attention.set_visibility(true, ["viewed-then-left".to_owned()], 30, &config()),
            [Effect::Withdraw(fresh)]
        );
    }

    #[test]
    fn mismatched_leftover_wait_banners_are_replaced_or_withdrawn() {
        let mut attention = Attention::new();
        attention.set_visibility(false, [], 0, &config());
        attention.observe("prompt-now", subject(), Some(NeedsInput), 0, &config());
        attention.observe("done-now", subject(), Some(DoneUnseen), 0, &config());
        let alive = HashSet::from(["prompt-now".to_owned(), "done-now".to_owned()]);

        let effects = attention.reconcile_delivered(
            [
                // Old "Finished its turn" banner, but now the agent needs input:
                // keep startup debounce so tick replaces it with "Waiting for your input".
                DeliveredBanner::new(
                    "tempest-attention-prompt-now",
                    Some(BODY_TURN_FINISHED.into()),
                ),
                // Old "Waiting for your input" banner, but the turn already finished:
                // withdraw the stale prompt banner immediately.
                DeliveredBanner::new("tempest-attention-done-now", Some(BODY_NEEDS_INPUT.into())),
            ],
            &alive,
        );
        assert_eq!(effects, [Effect::Withdraw("tempest-attention-done-now".into())]);
        assert_eq!(attention.next_due(), Some(NEEDS_INPUT_DEBOUNCE_MS));
        let ticked = attention.tick(NEEDS_INPUT_DEBOUNCE_MS, &config());
        let posted = notification(&ticked).unwrap();
        assert_eq!(posted.identifier, "tempest-attention-prompt-now");
        assert_eq!(posted.body, BODY_NEEDS_INPUT);
    }

    #[test]
    fn osc_banner_tracking_is_bounded_and_evicts_oldest() {
        let mut attention = Attention::new();
        let shell = Subject { kind: "shell".into(), ..subject() };
        attention.set_visibility(false, ["spam".to_owned()], 0, &config());

        let mut posted: Vec<String> = Vec::new();
        for i in 0..=MAX_OSC_DELIVERED_PER_TERMINAL {
            let effects = attention.terminal_notification(
                "spam",
                &shell,
                false,
                ("Ping", None),
                i as u64,
                &config(),
            );
            let id = notification(&effects).unwrap().identifier.clone();
            if i < MAX_OSC_DELIVERED_PER_TERMINAL {
                assert!(!effects.iter().any(|e| matches!(e, Effect::Withdraw(_))));
            } else {
                assert_eq!(effects[0], Effect::Withdraw(posted[0].clone()));
            }
            posted.push(id);
        }

        // Viewing the tab withdraws the remaining capped set, newest MAX entries.
        let withdrawn: Vec<String> = attention
            .set_visibility(true, ["spam".to_owned()], 1000, &config())
            .into_iter()
            .filter_map(|e| match e {
                Effect::Withdraw(id) => Some(id),
                _ => None,
            })
            .collect();
        assert_eq!(withdrawn, &posted[1..]);
    }

    #[test]
    fn notification_text() {
        let labelled =
            Subject { label: Some(" Reviewer ".into()), worktree_name: None, ..subject() };
        assert_eq!(labelled.agent_display(), "Reviewer");
        assert_eq!(labelled.worktree_display(), "app");
        assert_eq!(Subject { kind: "shell".into(), ..subject() }.agent_display(), "Agent");
        assert_eq!(Subject::default().worktree_display(), "Tempest");
    }

    #[test]
    fn what_quitting_would_interrupt() {
        assert_eq!(describe_busy(0, 0), "");
        assert_eq!(describe_busy(1, 0), "1 agent is working");
        assert_eq!(describe_busy(0, 2), "2 terminals are running a command");
        assert_eq!(describe_busy(3, 1), "3 agents are working and 1 terminal is running a command");
    }

    #[test]
    fn elapsed_times() {
        assert_eq!(elapsed(1000, 500), "0s");
        assert_eq!(elapsed(0, 59_999), "59s");
        assert_eq!(elapsed(0, 60_000), "1m");
        assert_eq!(elapsed(0, 3_599_000), "59m");
        assert_eq!(elapsed(0, 7_200_000), "2h");
        assert_eq!(elapsed(0, 200_000_000), "2d");
    }

    #[test]
    fn which_input_answers_a_prompt() {
        for input in ["\r", "1", "y", "N", "\x1b", "\x03", "yes\r"] {
            assert!(answers_a_prompt(input), "{input:?}");
        }
        for input in ["", "a", "4", "\x1b[A", "\x1b[I", "\x1b[<0;10;5M", "yes"] {
            assert!(!answers_a_prompt(input), "{input:?}");
        }
    }

    #[test]
    fn completion_notifications_can_be_suppressed_per_session() {
        let loud = ResolvedNotificationsConfig { play_sound: true, ..config() };
        let quiet = Subject { notify_on_complete: false, ..subject() };

        let mut attention = Attention::new();
        attention.set_visibility(false, [], 0, &loud);
        assert_eq!(attention.observe("review", quiet.clone(), Some(Working), 0, &loud), []);

        // Finishing a long turn does not notify, play sound, badge the Dock,
        // or enter `waiting()`, though the agent stays visible in `active()`.
        let effects = attention.observe("review", quiet.clone(), Some(DoneUnseen), 5000, &loud);
        assert!(effects.is_empty(), "expected no badge or notification effects, got {effects:?}");
        assert_eq!(attention.next_due(), None);
        assert!(attention.tick(10_000, &loud).is_empty());
        assert!(attention.waiting().is_empty());
        assert_eq!(attention.active().len(), 1);
        assert_eq!(attention.active()[0].state, DoneUnseen);

        // Permission prompts STILL notify, play sound, badge the Dock, and
        // enter `waiting()`.
        attention.observe("review", quiet.clone(), Some(Working), 11_000, &loud);
        let effects = attention.observe("review", quiet.clone(), Some(NeedsInput), 12_000, &loud);
        assert_eq!(effects, [Effect::Badge("1".into())]);
        assert_eq!(attention.waiting().len(), 1);
        assert_eq!(attention.waiting()[0].state, NeedsInput);
        assert_eq!(attention.next_due(), Some(12_000 + NEEDS_INPUT_DEBOUNCE_MS));
        let effects = attention.tick(12_000 + NEEDS_INPUT_DEBOUNCE_MS, &loud);
        let posted = notification(&effects).expect("permission prompt must still notify");
        assert_eq!(posted.body, BODY_NEEDS_INPUT);
        assert!(effects.iter().any(|e| matches!(e, Effect::Sound(_))));

        // Answering the prompt and finishing the turn withdraws the prompt
        // banner, clears the Dock badge, and stays quiet on completion.
        let effects = attention.observe("review", quiet.clone(), Some(DoneUnseen), 16_000, &loud);
        assert_eq!(
            effects,
            [Effect::Withdraw("tempest-attention-review".into()), Effect::Badge("".into())]
        );
        assert_eq!(attention.next_due(), None);
        assert!(attention.tick(20_000, &loud).is_empty());
    }

    #[test]
    fn suppressing_completion_cancels_pending_done_blocks_osc_and_withdraws_leftovers() {
        let mut attention = working();
        // Start a normal turn completion debounce, then flip notify_on_complete off.
        let effects = attention.observe("t1", subject(), Some(DoneUnseen), 4000, &config());
        assert_eq!(effects, [Effect::Badge("1".into())]);
        assert_eq!(attention.next_due(), Some(5500));

        let quiet = Subject { notify_on_complete: false, ..subject() };
        let effects = attention.observe("t1", quiet.clone(), Some(DoneUnseen), 4500, &config());
        assert_eq!(effects, [Effect::Badge("".into())]);
        assert_eq!(attention.next_due(), None);
        assert!(attention.tick(10_000, &config()).is_empty());

        // Hookless / Pi OSC 9/99 notifications are also suppressed for quiet sessions.
        let quiet_pi = Subject { kind: "pi".into(), notify_on_complete: false, ..subject() };
        assert!(
            attention
                .terminal_notification("pi-1", &quiet_pi, false, ("Done", None), 5000, &config())
                .is_empty()
        );

        // Startup reconciliation withdraws a leftover turn-finished banner for a
        // quiet session, while preserving a matching NeedsInput banner.
        let mut recon = Attention::new();
        recon.set_visibility(false, [], 0, &config());
        recon.observe("q-done", quiet.clone(), Some(DoneUnseen), 0, &config());
        recon.observe("q-ask", quiet, Some(NeedsInput), 0, &config());
        let alive = HashSet::from(["q-done".into(), "q-ask".into()]);
        let effects = recon.reconcile_delivered(
            [
                DeliveredBanner::new("tempest-attention-q-done", Some(BODY_TURN_FINISHED.into())),
                DeliveredBanner::new("tempest-attention-q-ask", Some(BODY_NEEDS_INPUT.into())),
            ],
            &alive,
        );
        assert_eq!(effects, [Effect::Withdraw("tempest-attention-q-done".into())]);
    }

    #[test]
    fn script_notifications_track_kept_tabs_and_leave_closed_ones_standing() {
        let mut attention = Attention::new();
        let run_subject = Subject {
            worktree_path: "/w/app".into(),
            worktree_name: Some("feature".into()),
            kind: "run".into(),
            label: Some("Build".into()),
            notify_on_complete: true,
        };

        // Succeeded background script closes its tab: banner survives forget()
        // and includes the terminal id so restarts cannot reuse the tag.
        let effects = attention.script_notification(
            "run-ok",
            &run_subject,
            "Completed",
            false,
            1000,
            &config(),
        );
        let posted = notification(&effects).expect("should post completion notification");
        assert_eq!(posted.title, "feature · Build");
        assert_eq!(posted.body, "Completed");
        assert_eq!(posted.terminal_id, None);
        assert_eq!(notification_terminal(&posted.identifier), None);
        assert!(attention.forget("run-ok", &config()).is_empty());

        // A fresh Attention instance (simulating an app restart) with the same
        // elapsed time and counter produces a distinct tag for a new terminal id.
        let mut restarted = Attention::new();
        let restarted_effects = restarted.script_notification(
            "run-ok-2",
            &run_subject,
            "Completed",
            false,
            1000,
            &config(),
        );
        let restarted_posted = notification(&restarted_effects).unwrap();
        assert_ne!(posted.identifier, restarted_posted.identifier);

        // Failed background script keeps its tab: banner links to terminal and withdraws on forget.
        let effects = attention.script_notification(
            "run-fail",
            &run_subject,
            "Failed (exit 2)",
            true,
            5000,
            &config(),
        );
        let failed = notification(&effects).expect("should post failure notification");
        assert_eq!(failed.title, "feature · Build");
        assert_eq!(failed.body, "Failed (exit 2)");
        assert_eq!(failed.terminal_id.as_deref(), Some("run-fail"));
        assert_eq!(notification_terminal(&failed.identifier), Some("run-fail"));
        let withdrawn = attention.forget("run-fail", &config());
        assert!(withdrawn.contains(&Effect::Withdraw(failed.identifier.clone())));

        // Respects silence and worktree mute.
        let mut silenced = config();
        silenced.silenced = true;
        assert!(
            attention
                .script_notification(
                    "run-silent",
                    &run_subject,
                    "Completed",
                    false,
                    9000,
                    &silenced
                )
                .is_empty()
        );
        let mut muted = config();
        muted.muted_worktree_paths.push("/w/app".into());
        assert!(
            attention
                .script_notification("run-muted", &run_subject, "Completed", false, 12000, &muted)
                .is_empty()
        );
    }
}
