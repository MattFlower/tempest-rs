//! Deciding when an agent deserves the user's attention: which
//! notifications to post and withdraw, when to play a sound, and what the
//! Dock badge says.
//!
//! What each agent is doing comes from outside (herdr-core holds it); this
//! module only watches the changes. It owns no timers and does nothing
//! itself: each call returns the [`Effect`]s to carry out, and
//! [`Attention::next_due`] says when to call [`Attention::tick`] next.
//! Times are milliseconds on any steady clock.

use std::collections::{HashMap, HashSet};

use crate::config::ResolvedNotificationsConfig;

/// What an agent is doing, most urgent first.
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
}

/// Who a terminal's agent is, for the text of a notification.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Subject {
    pub workspace_path: String,
    pub workspace_name: Option<String>,
    /// The tab kind: claude, codex, pi, antigravity, shell.
    pub kind: String,
    /// The tab's label, if the user gave it one.
    pub label: Option<String>,
}

impl Subject {
    pub fn workspace_display(&self) -> String {
        self.workspace_name.clone().unwrap_or_else(|| {
            self.workspace_path
                .rsplit('/')
                .find(|part| !part.is_empty())
                .unwrap_or("Tempest")
                .into()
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
    pub workspace_path: String,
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
    /// the longest-waiting.
    pub fn waiting(&self) -> Vec<WaitingAgent> {
        let mut waiting: Vec<WaitingAgent> = self
            .records
            .iter()
            .filter(|(_, record)| record.state.is_waiting())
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

    fn badge(&mut self, config: &ResolvedNotificationsConfig, effects: &mut Vec<Effect>) {
        let count = self
            .records
            .values()
            .filter(|record| record.state.is_waiting())
            .filter(|record| !config.muted_workspace_paths.contains(&record.subject.workspace_path))
            .count();
        let badge =
            if config.show_dock_badge && count > 0 { count.to_string() } else { String::new() };
        if badge != self.last_badge {
            self.last_badge = badge.clone();
            effects.push(Effect::Badge(badge));
        }
    }

    /// Record what a terminal's agent is doing now. `None` means it reports
    /// nothing (or is gone), which forgets it.
    pub fn observe(
        &mut self,
        terminal_id: &str,
        subject: Subject,
        state: Option<Activity>,
        now: u64,
        config: &ResolvedNotificationsConfig,
    ) -> Vec<Effect> {
        let Some(mut state) = state else {
            return self.forget(terminal_id, config);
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
                            if long_enough {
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

    /// A terminal ended or its tab closed.
    pub fn forget(
        &mut self,
        terminal_id: &str,
        config: &ResolvedNotificationsConfig,
    ) -> Vec<Effect> {
        let mut effects = Vec::new();
        self.pending.remove(terminal_id);
        if let Some(mut record) = self.records.remove(terminal_id) {
            Self::withdraw(&mut record, &mut effects);
        }
        self.badge(config, &mut effects);
        effects
    }

    /// Forget every terminal not in `alive`.
    pub fn retain(
        &mut self,
        alive: &HashSet<String>,
        config: &ResolvedNotificationsConfig,
    ) -> Vec<Effect> {
        let gone: Vec<String> =
            self.records.keys().filter(|id| !alive.contains(*id)).cloned().collect();
        gone.iter().flat_map(|id| self.forget(id, config)).collect()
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
        for id in &self.visible {
            self.pending.remove(id);
            if let Some(record) = self.records.get_mut(id) {
                Self::withdraw(record, &mut effects);
                if record.state == Activity::DoneUnseen {
                    record.state = Activity::Idle;
                    record.since = now;
                    record.notified = None;
                }
            }
        }
        self.badge(config, &mut effects);
        effects
    }

    /// The settings changed: drop what is now silenced or muted, and
    /// recount the badge.
    pub fn config_changed(&mut self, config: &ResolvedNotificationsConfig) -> Vec<Effect> {
        let records = &self.records;
        self.pending.retain(|id, _| {
            !config.silenced
                && records.get(id).is_some_and(|record| {
                    !config.muted_workspace_paths.contains(&record.subject.workspace_path)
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
                Waiting::Done => config.notify_on_turn_finished,
            };
            if record.state != kind.activity()
                || record.notified == Some(kind)
                || looking
                || config.silenced
                || config.muted_workspace_paths.contains(&record.subject.workspace_path)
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
                    record.subject.workspace_display(),
                    record.subject.agent_display()
                ),
                body: match kind {
                    Waiting::NeedsInput => "Waiting for your input",
                    Waiting::Done => "Finished its turn",
                }
                .to_owned(),
                workspace_path: record.subject.workspace_path.clone(),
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
            "codex" | "antigravity" => hooks_active,
            _ => false,
        };
        if covered
            || config.silenced
            || config.muted_workspace_paths.contains(&subject.workspace_path)
        {
            return Vec::new();
        }
        let mut effects = vec![Effect::Notify(Notification {
            identifier: self.terminal_notification_identifier(terminal_id, now),
            title: if title.is_empty() { "Terminal notification".into() } else { title.to_owned() },
            body: body.unwrap_or_default().to_owned(),
            workspace_path: subject.workspace_path.clone(),
            terminal_id: Some(terminal_id.to_owned()),
        })];
        self.sound(now, config, &mut effects);
        effects
    }
}

const ATTENTION_PREFIX: &str = "tempest-attention-";
const OSC_PREFIX: &str = "tempest-osc-";

/// The terminal a notification posted by [`Attention`] is about, from its
/// identifier, so that clicking the banner can bring that tab forward.
pub fn notification_terminal(identifier: &str) -> Option<&str> {
    if let Some(id) = identifier.strip_prefix(ATTENTION_PREFIX) {
        return Some(id).filter(|id| !id.is_empty());
    }
    // `{terminal}-{now}-{count}`: the last two parts are numbers, and the
    // terminal id may itself hold dashes.
    let rest = identifier.strip_prefix(OSC_PREFIX)?;
    let mut parts = rest.rsplitn(3, '-');
    let count = parts.next()?;
    let now = parts.next()?;
    let id = parts.next()?;
    let numeric = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    (numeric(count) && numeric(now) && !id.is_empty()).then_some(id)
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

/// Whether a terminal's foreground program is just its shell waiting at a
/// prompt, going by the program's name.
pub fn is_shell_name(name: &str) -> bool {
    let name = name.rsplit('/').next().unwrap_or(name).trim_start_matches('-');
    matches!(name, "zsh" | "bash" | "fish" | "sh" | "dash" | "ksh" | "tcsh" | "csh" | "nu" | "pwsh")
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
            workspace_path: "/ws/app".into(),
            workspace_name: Some("app".into()),
            kind: "claude".into(),
            label: None,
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
            muted_workspace_paths: vec!["/ws/app".into()],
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
    fn the_badge_counts_waiting_agents_outside_muted_workspaces() {
        let mut attention = working();
        let other = Subject { workspace_path: "/ws/other".into(), ..subject() };
        attention.observe("t1", subject(), Some(NeedsInput), 1, &config());
        let effects = attention.observe("t2", other.clone(), Some(DoneUnseen), 2, &config());
        assert_eq!(effects, [Effect::Badge("2".into())]);
        assert_eq!(attention.observe("t3", other, Some(Working), 3, &config()), []);

        let muted = ResolvedNotificationsConfig {
            muted_workspace_paths: vec!["/ws/other".into()],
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
            muted_workspace_paths: vec!["/ws/app".into()],
            ..config()
        };
        assert!(post("shell", false, &muted).is_empty());
    }

    #[test]
    fn notification_text() {
        let labelled =
            Subject { label: Some(" Reviewer ".into()), workspace_name: None, ..subject() };
        assert_eq!(labelled.agent_display(), "Reviewer");
        assert_eq!(labelled.workspace_display(), "app");
        assert_eq!(Subject { kind: "shell".into(), ..subject() }.agent_display(), "Agent");
        assert_eq!(Subject::default().workspace_display(), "Tempest");
    }

    #[test]
    fn what_quitting_would_interrupt() {
        assert_eq!(describe_busy(0, 0), "");
        assert_eq!(describe_busy(1, 0), "1 agent is working");
        assert_eq!(describe_busy(0, 2), "2 terminals are running a command");
        assert_eq!(describe_busy(3, 1), "3 agents are working and 1 terminal is running a command");
        for shell in ["zsh", "-zsh", "/bin/bash", "fish"] {
            assert!(is_shell_name(shell), "{shell}");
        }
        for program in ["vim", "cargo", "zshy", ""] {
            assert!(!is_shell_name(program), "{program}");
        }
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
}
