//! What herdr-core says about Tempest's terminals, turned into the
//! phone's terms: agents and terminals with a status, and worktrees with a
//! summary.
//!
//! This is where labels are read, so that no phone ever reads them. The
//! rules are the app's (`app_view/agents.rs`): the status word and turns
//! go through `Activity::from_report`, a status the hook could only leave
//! in the labels counts a turn as the app counts it, a terminal on an SSH
//! host belongs only to a folder on that same host, and a worktree's dot is
//! `Activity::summary` over its running terminals that report one. Which
//! terminals have a tab is what the Session Manager says, from the tabs the
//! app saves (`session-state.json`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use serde_json::Value;
use tempest_core::attention::{Activity, Subject, reports_needing_input};
use tempest_core::hosts::{HostFolder, HostFolders};
use tempest_core::session_state::SessionState;
use tempest_hc::{HcEvent, HcTerminal, labels};

use crate::api::{Agent, AgentKind, AgentStatus, Placement, Terminal, Worktree};

/// A worktree Tempest knows, before its summary is worked out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnownWorktree {
    pub id: String,
    pub name: String,
    /// What the sidebar calls it instead, if it has been given a title.
    pub title: Option<String>,
    pub path: String,
    pub repo_id: String,
    pub repo_name: String,
    /// Its repository's path on this Mac; empty for a folder on a host.
    pub repo_path: String,
    /// The machine, for a folder on an SSH host.
    pub host: Option<String>,
}

impl KnownWorktree {
    /// A folder on an SSH host, where the sidebar lists it: a working copy
    /// of a repository there that is the same project as one of `local`
    /// goes with that repository; one of any other repository there goes
    /// under that repository, in its machine's section; a plain folder
    /// goes straight under its machine.
    pub fn of_host_folder(
        folder: &HostFolder,
        hosts: &HostFolders,
        local: &[KnownWorktree],
    ) -> Option<KnownWorktree> {
        let path = tempest_core::hosts::host_path(&folder.machine, &folder.path)?;
        let repo = folder.repo.as_deref().and_then(|repo| hosts.repo_at(&folder.machine, repo));
        let linked = repo.and_then(|repo| {
            let here = repo.local_repo.as_deref()?;
            local.iter().find(|worktree| worktree.repo_path == here)
        });
        let (repo_id, repo_name) = match (linked, repo) {
            (Some(here), _) => (here.repo_id.clone(), here.repo_name.clone()),
            (None, Some(repo)) => {
                (tempest_core::hosts::host_path(&repo.machine, &repo.path)?, repo.name.clone())
            }
            (None, None) => (format!("ssh://{}", folder.machine), folder.machine.clone()),
        };
        Some(KnownWorktree {
            id: path.clone(),
            name: folder.name.clone(),
            title: folder.title.clone(),
            path,
            repo_id,
            repo_name,
            repo_path: String::new(),
            host: Some(folder.machine.clone()),
        })
    }
}

/// One tab the app saved.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SavedTab {
    pub label: String,
    /// The worktree it was saved under, when it says.
    pub worktree: Option<String>,
}

/// What the app saved of its tabs: which terminals a tab shows, and what
/// the tab is called. Detached windows count as much as the main one. Only
/// tabs Tempest would restore count: those of a local worktree whose
/// directory is gone do not.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SavedTabs {
    /// By the terminal id it shows.
    pub tabs: HashMap<String, SavedTab>,
    /// Worktrees hidden from the sidebar.
    pub hidden: HashSet<String>,
}

impl SavedTabs {
    /// Read the app's `session-state.json`. With no file the app has saved
    /// no tabs; a file that cannot be read, or that a later Tempest wrote,
    /// gives `None`. Only reads: the file is the app's, and is never moved
    /// or rewritten from here.
    pub fn read(file: &Path) -> Option<SavedTabs> {
        let bytes = match std::fs::read(file) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Some(SavedTabs::default());
            }
            Err(_) => return None,
        };
        let mut state: SessionState = serde_json::from_slice(&bytes).ok()?;
        if state.is_too_new() {
            return None;
        }
        state.drop_missing_worktrees();
        Some(SavedTabs::of(&state))
    }

    pub fn of(state: &SessionState) -> SavedTabs {
        let trees =
            state.worktrees.iter().map(|(path, worktree)| (Some(path), &worktree.pane_tree)).chain(
                state.windows.iter().flatten().filter_map(|window| {
                    Some((window.worktree_path.as_ref(), window.pane_tree.as_ref()?))
                }),
            );
        let tabs = trees
            .flat_map(|(worktree, tree)| tree.tabs().into_iter().map(move |tab| (worktree, tab)))
            .filter_map(|(worktree, tab)| {
                let saved = SavedTab { label: tab.label.clone(), worktree: worktree.cloned() };
                Some((tab.terminal_id.clone()?, saved))
            })
            .collect();
        let hidden = state.hidden_worktree_paths.iter().flatten().cloned().collect();
        SavedTabs { tabs, hidden }
    }

    /// The tab that shows terminal `id` of `worktree`. A terminal on
    /// another machine is shown only by a tab of its own host folder; a
    /// local tab never shows it, as in the app, where a remote terminal
    /// never stands in for a local tab with the same id.
    fn showing(&self, id: &str, worktree: &str, remote: bool) -> Option<&SavedTab> {
        let tab = self.tabs.get(id)?;
        let fits = if remote {
            tab.worktree.as_deref() == Some(worktree)
        } else {
            !tab.worktree.as_deref().is_some_and(tempest_core::hosts::is_host_path)
        };
        fits.then_some(tab)
    }
}

/// One terminal as last heard, with what only a watcher can know.
#[derive(Clone, Debug)]
struct Tracked {
    terminal: HcTerminal,
    /// Turns counted here for statuses that came through the labels,
    /// which the core never saw end.
    extra_turns: u64,
    /// When the hook last left a status in the labels.
    labelled_at: u64,
    /// Whether it has reported a status since it started, which stays true
    /// once its current report is gone (it exited, or the core lost it).
    reported: bool,
    /// When `tempest.seen` last changed, or was first read.
    seen_at: u64,
    /// Whether the core counted a turn for the prompt it is at, so that
    /// `tempest.seen` can say it was looked at. It counts one when an agent
    /// stops working, and none for a prompt that comes while it is idle.
    /// Taken as counted where nobody watched it come.
    prompt_counted: bool,
    /// Whether it stopped working just now, and the core has yet to count
    /// the turn: that is the next event.
    turn_due: bool,
}

impl Tracked {
    fn new(terminal: HcTerminal, now: u64) -> Tracked {
        let labelled_at = terminal.labelled_state().map_or(0, |(at, _)| at);
        let reported = terminal.reported_state().is_some() || terminal.turn > 0;
        Tracked {
            terminal,
            extra_turns: 0,
            labelled_at,
            reported,
            seen_at: now,
            prompt_counted: true,
            turn_due: false,
        }
    }

    /// Go on from `old`, the same terminal as it was before a new listing.
    fn carry_on(&mut self, old: &Tracked) {
        self.reported |= old.reported;
        if old.seen() == self.seen() {
            self.seen_at = old.seen_at;
        }
        self.extra_turns = old.extra_turns;
        if self.labelled_at > old.labelled_at
            && let Some((_, state)) = self.terminal.labelled_state()
            && ends_turn(old.terminal.reported_state(), state)
        {
            self.extra_turns += 1;
        }
        // A prompt the core counts raises the turn, so this one was not,
        // or it is the one from before.
        if self.is_blocked() && self.terminal.turn == old.terminal.turn {
            self.prompt_counted = old.is_blocked() && old.prompt_counted;
            if old.is_blocked() && !old.prompt_counted {
                // Its name goes by this.
                self.terminal.status_ms = old.terminal.status_ms;
            }
        }
    }

    /// Whether the core has it at a prompt.
    fn is_blocked(&self) -> bool {
        self.terminal.status.as_ref().is_some_and(|status| status.state == "blocked")
    }

    /// The turn last looked at.
    fn seen(&self) -> u64 {
        self.terminal.labels.get(labels::SEEN).and_then(|seen| seen.parse().ok()).unwrap_or(0)
    }

    /// Whether the status it has now came through the labels.
    fn is_labelled(&self) -> bool {
        self.terminal.labelled_state().is_some_and(|(at, _)| {
            self.terminal.status.is_none() || at > self.terminal.status_ms.unwrap_or(0)
        })
    }
}

/// Whether a status in the labels ends a turn that began as `was`.
fn ends_turn(was: Option<&str>, state: &str) -> bool {
    was == Some("working") && !matches!(state, "working" | "blocked")
}

/// What an agent is doing, for whoever decides about notifications.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Doing {
    /// Nothing, and nothing it finished.
    Nothing,
    Working,
    NeedsInput,
    /// It finished its last turn.
    Finished,
    Ended {
        /// Not by a person or by herdr-core stopping.
        by_itself: bool,
        /// How, if it was with an error.
        error: Option<String>,
        /// Whether it had finished a turn nobody had looked at.
        unseen: bool,
    },
}

/// An agent as the notifier watches it. Never sent to a phone as it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Watched {
    pub id: String,
    pub subject: Subject,
    pub worktree_id: Option<String>,
    pub doing: Doing,
    /// Names what it is waiting for now, the same after a restart.
    pub key: String,
    pub since: u64,
    /// When Tempest said that this was on screen, if it did.
    pub seen_at: Option<u64>,
    /// It stopped working at `since`, and herdr-core has yet to count the
    /// turn. Until it has, `doing` and `key` are not to be gone by.
    pub settling: bool,
}

/// What agents and plain terminals have alike.
struct Common {
    id: String,
    kind: String,
    /// The saved tab's label, else the one given at launch.
    label: Option<String>,
    status: AgentStatus,
    reports_status: bool,
    /// What a running terminal reports now, for its worktree's dot.
    dot: Option<Activity>,
    status_since: Option<u64>,
    exit_code: Option<i32>,
    worktree_path: String,
    worktree_id: Option<String>,
    worktree_name: Option<String>,
    host: Option<String>,
    created_at: Option<u64>,
    placement: Option<Placement>,
}

#[derive(Default)]
pub struct Model {
    /// By herdr-core address (`t7`, or `host/t7` on another machine).
    terminals: HashMap<String, Tracked>,
    worktrees: Vec<KnownWorktree>,
    /// What `hosts.json` says of other machines.
    hosts: HostFolders,
    /// Its folders as worktrees, placed as the sidebar places them.
    host_folders: Vec<KnownWorktree>,
    /// `None` until read, or when the app's file could not be.
    tabs: Option<SavedTabs>,
}

impl Model {
    /// Start again from a fresh listing.
    pub fn replace(&mut self, terminals: Vec<HcTerminal>, now: u64) {
        let was = std::mem::take(&mut self.terminals);
        self.terminals = terminals
            .into_iter()
            .map(|terminal| {
                let mut tracked = Tracked::new(terminal, now);
                if let Some(old) = was.get(&tracked.terminal.address)
                    && old.terminal.created_ms == tracked.terminal.created_ms
                {
                    tracked.carry_on(old);
                }
                (tracked.terminal.address.clone(), tracked)
            })
            .collect();
    }

    pub fn set_worktrees(&mut self, worktrees: Vec<KnownWorktree>) {
        self.worktrees = worktrees;
        self.place_host_folders();
    }

    pub fn set_host_folders(&mut self, hosts: HostFolders) {
        self.hosts = hosts;
        self.place_host_folders();
    }

    fn place_host_folders(&mut self) {
        self.host_folders = self
            .hosts
            .folders
            .iter()
            .filter_map(|folder| {
                KnownWorktree::of_host_folder(folder, &self.hosts, &self.worktrees)
            })
            .collect();
    }

    pub fn set_tabs(&mut self, tabs: Option<SavedTabs>) {
        self.tabs = tabs;
    }

    fn known(&self) -> impl Iterator<Item = &KnownWorktree> {
        self.worktrees.iter().chain(&self.host_folders)
    }

    /// Apply one change herdr-core announced. `now` stamps a status
    /// change, since the event does not carry its time.
    pub fn apply(&mut self, event: &HcEvent, now: u64) {
        self.apply_event(event, now);
        if let Some(tracked) =
            event.terminal.as_deref().and_then(|address| self.terminals.get_mut(address))
        {
            tracked.reported |= tracked.terminal.reported_state().is_some();
        }
    }

    fn apply_event(&mut self, event: &HcEvent, now: u64) {
        let Some(address) = event.terminal.as_deref() else {
            return;
        };
        if event.kind == "created" {
            if let Ok(terminal) = serde_json::from_value::<HcTerminal>(event.data.clone()) {
                self.terminals.insert(address.to_owned(), Tracked::new(terminal, now));
            }
            return;
        }
        if event.kind == "removed" {
            self.terminals.remove(address);
            return;
        }
        let Some(tracked) = self.terminals.get_mut(address) else {
            return;
        };
        let was_seen = tracked.seen();
        let terminal = &mut tracked.terminal;
        match event.kind.as_str() {
            "status" => {
                let was = terminal.status.take().map(|status| status.state);
                terminal.status = serde_json::from_value(event.data["status"].clone()).ok();
                terminal.status_ms = Some(now);
                let is = terminal.status.as_ref().map(|status| status.state.as_str());
                // The turn it counts, if any, is the next event.
                tracked.turn_due = is.is_some_and(|is| ends_turn(was.as_deref(), is));
                if is == Some("blocked") && was.as_deref() != Some("blocked") {
                    tracked.prompt_counted = false;
                }
            }
            "turn" => {
                if let Some(turn) = event.data["turn"].as_u64() {
                    terminal.turn = turn;
                    tracked.prompt_counted = true;
                    tracked.turn_due = false;
                }
            }
            "labels" => {
                let Some(new) = event.data["labels"].as_object() else {
                    return;
                };
                let was = terminal.reported_state().map(str::to_owned);
                // The event carries the whole set.
                terminal.labels = new
                    .iter()
                    .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
                    .collect::<BTreeMap<_, _>>();
                if let Some((at, state)) = terminal.labelled_state()
                    && at > tracked.labelled_at
                {
                    tracked.labelled_at = at;
                    if ends_turn(was.as_deref(), state) {
                        tracked.extra_turns += 1;
                    }
                }
                if tracked.seen() != was_seen {
                    tracked.seen_at = now;
                }
            }
            "finished" => {
                terminal.state = "finished".into();
                terminal.status = None;
                terminal.exit_code = event.data["exit_code"].as_i64().map(|code| code as i32);
                terminal.signal = event.data["signal"].as_i64().map(|signal| signal as i32);
                terminal.reason = event.data["reason"].as_str().map(str::to_owned);
                terminal.finished_ms = event.data["finished_ms"].as_u64();
                terminal.status_ms =
                    event.data["finished_ms"].as_u64().or(Some(now)).filter(|ms| *ms > 0);
            }
            "lost" => terminal.status = None,
            "restarted" => {
                if let Some(Value::Object(_)) = event.data.get("terminal")
                    && let Ok(fresh) = serde_json::from_value(event.data["terminal"].clone())
                {
                    *terminal = fresh;
                }
                terminal.state = "live".into();
            }
            _ => {}
        }
    }

    /// One of each id, from `make`: where two terminals carry one id, the
    /// live one wins, then the newer.
    fn choose<T>(&self, make: impl Fn(&Tracked) -> Option<(String, T)>) -> BTreeMap<String, T> {
        let mut chosen: BTreeMap<String, (&Tracked, T)> = BTreeMap::new();
        for tracked in self.terminals.values() {
            let Some((id, item)) = make(tracked) else {
                continue;
            };
            let better = match chosen.get(&id) {
                None => true,
                Some((other, _)) => {
                    let key = |t: &Tracked| (t.terminal.is_live(), t.terminal.created_ms);
                    key(tracked) > key(other)
                }
            };
            if better {
                chosen.insert(id, (tracked, item));
            }
        }
        chosen.into_iter().map(|(id, (_, item))| (id, item)).collect()
    }

    /// Every agent, by id.
    pub fn agents(&self) -> BTreeMap<String, Agent> {
        self.view().agents
    }

    /// Every terminal that runs no coding agent, by id.
    pub fn plain_terminals(&self) -> BTreeMap<String, Terminal> {
        self.view().terminals
    }

    /// What the phone sees: agents and plain terminals, one of each id
    /// across both, and the worktrees with their summaries.
    pub fn view(&self) -> View {
        let chosen = self.choose(|tracked| {
            let common = self.common(tracked)?;
            let id = common.id.clone();
            let dot = common.dot.map(|activity| {
                (common.worktree_path.clone(), activity, reports_needing_input(&common.kind))
            });
            let entry = match tempest_control::types::AgentKind::parse(&common.kind) {
                Some(kind) => Entry::Agent(self.agent(tracked, common, kind)),
                None => Entry::Terminal(Self::plain_terminal(common)),
            };
            Some((id, (entry, dot)))
        });
        let mut agents = BTreeMap::new();
        let mut terminals = BTreeMap::new();
        let mut dots = Vec::new();
        for (id, (entry, dot)) in chosen {
            match entry {
                Entry::Agent(agent) => drop(agents.insert(id, agent)),
                Entry::Terminal(terminal) => drop(terminals.insert(id, terminal)),
            }
            dots.extend(dot);
        }
        let worktrees = self.worktrees(&agents, &dots);
        View { agents, terminals, worktrees }
    }

    /// Every agent as the notifier watches it, by id.
    pub fn watched(&self) -> BTreeMap<String, Watched> {
        // Chosen among the plain terminals too, as in `view`: an agent's
        // old terminal is not the agent when a shell has its id now.
        let chosen = self.choose(|tracked| {
            let common = self.common(tracked)?;
            let is_agent = tempest_control::types::AgentKind::parse(&common.kind).is_some();
            Some((common.id.clone(), is_agent.then(|| self.watch(tracked, common))))
        });
        chosen.into_iter().filter_map(|(id, agent)| Some((id, agent?))).collect()
    }

    fn watch(&self, tracked: &Tracked, common: Common) -> Watched {
        let terminal = &tracked.terminal;
        let (turn, seen) = (terminal.turn + tracked.extra_turns, tracked.seen());
        let labelled = tracked.is_labelled();
        let doing = if terminal.is_live() {
            match Activity::from_report(terminal.reported_state(), turn, 0) {
                Some(Activity::NeedsInput) => Doing::NeedsInput,
                Some(Activity::Working) => Doing::Working,
                Some(Activity::DoneUnseen) => Doing::Finished,
                Some(Activity::Idle) | None => Doing::Nothing,
            }
        } else {
            let error = match (terminal.exit_code, terminal.signal) {
                (_, Some(signal)) => Some(format!("signal {signal}")),
                (Some(code), None) if code != 0 => Some(format!("exit code {code}")),
                _ => None,
            };
            let by_itself = terminal.reason.as_deref() == Some("exited");
            Doing::Ended { by_itself, error, unseen: turn > seen }
        };
        let ended_at = terminal.finished_ms.filter(|_| !terminal.is_live());
        let since = ended_at.or(common.status_since).unwrap_or(terminal.created_ms);
        let counted = doing != Doing::NeedsInput || tracked.prompt_counted;
        let what = match &doing {
            Doing::Ended { .. } => format!("ended.{}", terminal.finished_ms.unwrap_or(0)),
            _ if labelled => format!("at.{}", tracked.labelled_at),
            _ if counted => format!("turn.{turn}"),
            _ => format!("at.{since}"),
        };
        let seen_at = match doing {
            Doing::NeedsInput if labelled || !counted => None,
            _ => (seen >= turn).then_some(tracked.seen_at),
        };
        let worktree = self.known().find(|worktree| worktree.path == common.worktree_path);
        Watched {
            subject: Subject {
                worktree_name: worktree
                    .and_then(|worktree| worktree.title.clone())
                    .or(common.worktree_name),
                worktree_path: common.worktree_path,
                kind: common.kind,
                label: common.label,
                notify_on_complete: terminal
                    .labels
                    .get(labels::NOTIFY_ON_COMPLETE)
                    .is_none_or(|value| value != "0"),
            },
            id: common.id,
            worktree_id: common.worktree_id,
            key: format!("{}.{what}", terminal.created_ms),
            doing,
            since,
            seen_at,
            settling: tracked.turn_due && !labelled && terminal.is_live(),
        }
    }

    fn common(&self, tracked: &Tracked) -> Option<Common> {
        let terminal = &tracked.terminal;
        let label = |key: &str| terminal.labels.get(key).filter(|value| !value.is_empty());
        if label(labels::OWNER).map(String::as_str) != Some("1") {
            return None;
        }
        let id = label(labels::TERMINAL)?.clone();
        let worktree_path = label(labels::WORKTREE).cloned().unwrap_or_default();
        // A terminal on another machine belongs to a folder on that machine
        // or to nothing.
        let host = match terminal.address.split_once('/') {
            Some((machine, _)) => {
                let of = tempest_core::hosts::parse_host_path(&worktree_path).map(|(m, _)| m);
                if of != Some(machine) {
                    return None;
                }
                Some(machine.to_owned())
            }
            None => None,
        };
        let activity = Activity::from_report(
            terminal.reported_state(),
            terminal.turn + tracked.extra_turns,
            tracked.seen(),
        );
        let status = if !terminal.is_live() {
            AgentStatus::Exited
        } else {
            activity.map_or(AgentStatus::Idle, AgentStatus::of)
        };
        let status_since = if tracked.is_labelled() && terminal.is_live() {
            Some(tracked.labelled_at).filter(|at| *at > 0)
        } else {
            terminal.status_ms
        };
        let worktree = self.known().find(|worktree| worktree.path == worktree_path);
        let saved = self.tabs.as_ref();
        // A saved tab shows a local terminal again only while it runs: on
        // opening, Tempest gives a tab whose terminal has ended a new one.
        let tab = saved.and_then(|tabs| tabs.showing(&id, &worktree_path, host.is_some()));
        let placement = saved.map(|_| {
            if tab.is_some() && (host.is_some() || terminal.is_live()) {
                Placement::InTab
            } else if terminal.is_live() && worktree.is_some() {
                Placement::NoTab
            } else {
                Placement::Orphaned
            }
        });
        let tab_label = tab.map(|tab| &tab.label).filter(|label| !label.trim().is_empty()).cloned();
        Some(Common {
            kind: label(labels::KIND).cloned().unwrap_or_default(),
            label: tab_label.or_else(|| label(labels::LABEL).cloned()),
            status,
            reports_status: tracked.reported || activity.is_some(),
            dot: activity.filter(|_| terminal.is_live()),
            status_since,
            exit_code: terminal.exit_code.filter(|_| !terminal.is_live()),
            worktree_id: worktree.map(|worktree| worktree.id.clone()),
            worktree_name: worktree.map(|worktree| worktree.name.clone()).or_else(|| {
                worktree_path.rsplit('/').find(|part| !part.is_empty()).map(str::to_owned)
            }),
            worktree_path,
            host,
            created_at: Some(terminal.created_ms).filter(|ms| *ms > 0),
            placement,
            id,
        })
    }

    fn agent(
        &self,
        tracked: &Tracked,
        common: Common,
        kind: tempest_control::types::AgentKind,
    ) -> Agent {
        let needs =
            (common.status == AgentStatus::NeedsInput).then(|| self.needs(tracked)).flatten();
        let parent = tracked.terminal.labels.get(labels::PARENT).filter(|value| !value.is_empty());
        Agent {
            id: common.id,
            kind: AgentKind::of(kind),
            label: common.label.unwrap_or_else(|| kind.default_label().to_owned()),
            status: common.status,
            needs,
            status_since: common.status_since,
            worktree_path: common.worktree_path,
            worktree_id: common.worktree_id,
            worktree_name: common.worktree_name,
            host: common.host,
            parent_id: parent.cloned(),
            created_at: common.created_at,
            placement: common.placement,
            exit_code: common.exit_code,
            reports_status: Some(common.reports_status),
            turn: Some(tracked.terminal.turn + tracked.extra_turns),
            request_id: tracked.terminal.labels.get(labels::REQUEST).cloned(),
        }
    }

    fn plain_terminal(common: Common) -> Terminal {
        Terminal {
            id: common.id,
            kind: if common.kind.is_empty() { "shell".to_owned() } else { common.kind },
            label: common.label.unwrap_or_else(|| "Shell".to_owned()),
            status: common.status,
            reports_status: common.reports_status,
            status_since: common.status_since,
            exit_code: common.exit_code,
            worktree_path: common.worktree_path,
            worktree_id: common.worktree_id,
            worktree_name: common.worktree_name,
            host: common.host,
            created_at: common.created_at,
            placement: common.placement,
        }
    }

    /// What a blocked agent waits on, from whichever report is the later.
    fn needs(&self, tracked: &Tracked) -> Option<String> {
        let terminal = &tracked.terminal;
        let labelled = terminal
            .labels
            .get(labels::STATUS)
            .and_then(|status| status.split_once(':').map(|(_, kind)| kind.to_owned()));
        let own = terminal.status.as_ref().and_then(|status| status.kind.clone());
        if tracked.is_labelled() { labelled } else { own }.filter(|kind| !kind.is_empty())
    }

    /// The worktrees and host folders, each with its agents' summary
    /// (`status`) and the dot the sidebar gives it (`dot`):
    /// `Activity::summary` over what its running terminals report now.
    fn worktrees(
        &self,
        agents: &BTreeMap<String, Agent>,
        dots: &[(String, Activity, bool)],
    ) -> Vec<Worktree> {
        let hidden = self.tabs.as_ref().map(|tabs| &tabs.hidden);
        self.known()
            .map(|known| Worktree {
                id: known.id.clone(),
                name: known.name.clone(),
                path: known.path.clone(),
                repo_id: known.repo_id.clone(),
                repo_name: known.repo_name.clone(),
                status: agents
                    .values()
                    .filter(|agent| agent.worktree_path == known.path)
                    .min_by_key(|agent| agent.status.urgency(agent.kind))
                    .map(|agent| agent.status),
                dot: Activity::summary(
                    dots.iter()
                        .filter(|(path, ..)| *path == known.path)
                        .map(|(_, activity, asks)| (*activity, *asks)),
                )
                .map(AgentStatus::of),
                host: known.host.clone(),
                hidden: hidden.is_some_and(|hidden| hidden.contains(&known.path)),
                title: known.title.clone(),
            })
            .collect()
    }
}

/// What the phone sees of the core, worked out at once.
pub struct View {
    pub agents: BTreeMap<String, Agent>,
    pub terminals: BTreeMap<String, Terminal>,
    pub worktrees: Vec<Worktree>,
}

enum Entry {
    Agent(Agent),
    Terminal(Terminal),
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn terminal(address: &str, extra: Value) -> HcTerminal {
        let mut record = json!({
            "address": address, "state": "live", "created_ms": 10, "turn": 0,
            "labels": {
                "tempest": "1", "tempest.terminal": "a1", "tempest.kind": "claude",
                "tempest.workspace": "/w/one",
            },
        });
        if let (Some(record), Some(extra)) = (record.as_object_mut(), extra.as_object()) {
            for (key, value) in extra {
                record.insert(key.clone(), value.clone());
            }
        }
        serde_json::from_value(record).unwrap()
    }

    fn event(kind: &str, terminal: &str, data: Value) -> HcEvent {
        HcEvent { seq: 0, kind: kind.into(), terminal: Some(terminal.into()), data }
    }

    fn status_of(model: &Model) -> AgentStatus {
        model.agents()["a1"].status
    }

    #[test]
    fn statuses_follow_the_core_and_the_turn_last_seen() {
        let mut model = Model::default();
        model.replace(vec![terminal("t1", json!({}))], 0);
        assert_eq!(status_of(&model), AgentStatus::Idle, "reports nothing yet");
        model.apply(&event("status", "t1", json!({"status": {"state": "working"}})), 100);
        assert_eq!(status_of(&model), AgentStatus::Working);
        assert_eq!(model.agents()["a1"].status_since, Some(100));
        model.apply(
            &event("status", "t1", json!({"status": {"state": "blocked", "kind": "permission"}})),
            200,
        );
        assert_eq!(status_of(&model), AgentStatus::NeedsInput);
        assert_eq!(model.agents()["a1"].needs.as_deref(), Some("permission"));
        model.apply(&event("status", "t1", json!({"status": {"state": "idle"}})), 300);
        model.apply(&event("turn", "t1", json!({"turn": 1})), 300);
        assert_eq!(status_of(&model), AgentStatus::FinishedUnseen);
        let seen = json!({"labels": {
            "tempest": "1", "tempest.terminal": "a1", "tempest.kind": "claude",
            "tempest.workspace": "/w/one", "tempest.seen": "1",
        }});
        model.apply(&event("labels", "t1", seen), 400);
        assert_eq!(status_of(&model), AgentStatus::Idle);
        model.apply(&event("finished", "t1", json!({"exit_code": 0, "finished_ms": 500})), 500);
        assert_eq!(status_of(&model), AgentStatus::Exited);
        assert_eq!(model.agents()["a1"].status_since, Some(500));
        model.apply(&event("removed", "t1", json!({})), 600);
        assert!(model.agents().is_empty());
    }

    fn watched(model: &Model) -> Watched {
        model.watched()["a1"].clone()
    }

    #[test]
    fn each_wait_is_told_from_the_next_and_from_one_that_was_seen() {
        let mut model = Model::default();
        model.replace(vec![terminal("t1", json!({"created_ms": 7}))], 50);
        assert_eq!(watched(&model).doing, Doing::Nothing);
        let status = |state: &str| event("status", "t1", json!({"status": {"state": state}}));
        let turn = |turn: u64| event("turn", "t1", json!({ "turn": turn }));
        let seen = |turn: u64| {
            let labels = json!({"labels": {
                "tempest": "1", "tempest.terminal": "a1", "tempest.kind": "claude",
                "tempest.workspace": "/w/one", "tempest.seen": turn.to_string(),
            }});
            event("labels", "t1", labels)
        };
        // herdr-core says that it stopped, and then counts the turn.
        model.apply(&status("blocked"), 100);
        let before = watched(&model);
        assert_eq!((before.doing, before.seen_at), (Doing::NeedsInput, None));
        model.apply(&turn(1), 101);
        let first = watched(&model);
        assert_eq!((first.key.as_str(), first.seen_at), ("7.turn.1", None));
        model.apply(&seen(1), 300);
        assert_eq!(watched(&model).seen_at, Some(300));
        // The same after a new listing, with the time it was heard.
        let listed = terminal(
            "t1",
            json!({"created_ms": 7, "turn": 1, "status": {"state": "blocked"}, "labels": {
                "tempest": "1", "tempest.terminal": "a1", "tempest.kind": "claude",
                "tempest.workspace": "/w/one", "tempest.seen": "1",
            }}),
        );
        model.replace(vec![listed], 900);
        assert_eq!((watched(&model).key, watched(&model).seen_at), (first.key, Some(300)));
        // A prompt while it is idle: no turn is counted, so an old label
        // does not say that it was seen.
        model.apply(&status("idle"), 1000);
        model.apply(&status("blocked"), 2000);
        let uncounted = watched(&model);
        assert_eq!((uncounted.key.as_str(), uncounted.seen_at), ("7.at.2000", None));
        // A finished turn, and the end of it all.
        model.apply(&status("working"), 3000);
        assert_eq!(watched(&model).doing, Doing::Working);
        model.apply(&status("idle"), 4000);
        model.apply(&turn(2), 4001);
        let finished = watched(&model);
        assert_eq!((finished.doing, finished.key.as_str()), (Doing::Finished, "7.turn.2"));
        let end = json!({"exit_code": 3, "finished_ms": 5000, "reason": "exited"});
        model.apply(&event("finished", "t1", end), 5001);
        let ended = watched(&model);
        let error = Some("exit code 3".to_owned());
        assert_eq!(ended.doing, Doing::Ended { by_itself: true, error, unseen: true });
        assert_eq!(ended.key, "7.ended.5000");
    }

    #[test]
    fn a_new_listing_changes_nothing_about_what_an_agent_waits_for() {
        let mut model = Model::default();
        let labels = |extra: Value| {
            let mut labels = json!({
                "tempest": "1", "tempest.terminal": "a1", "tempest.kind": "claude",
                "tempest.workspace": "/w/one", "tempest.seen": "1",
            });
            labels.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            labels
        };
        let listed = |turn: u64, state: &str, status_ms: u64| {
            let status = json!({ "state": state });
            terminal(
                "t1",
                json!({"created_ms": 7, "turn": turn, "status": status, "status_ms": status_ms,
                    "labels": labels(json!({}))}),
            )
        };
        let status = |state: &str| event("status", "t1", json!({"status": {"state": state}}));
        // A prompt that came while it was idle: no turn is counted.
        model.replace(vec![listed(1, "idle", 100)], 100);
        model.apply(&status("blocked"), 2000);
        let prompt = watched(&model);
        assert_eq!((prompt.key.as_str(), prompt.seen_at), ("7.at.2000", None));
        model.replace(vec![listed(1, "blocked", 1990)], 3000);
        assert_eq!(watched(&model), prompt);
        // One that came while nobody listened was not counted either.
        model.replace(vec![listed(1, "idle", 3500)], 3600);
        model.replace(vec![listed(1, "blocked", 4000)], 5000);
        let prompt = watched(&model);
        assert_eq!((prompt.key.as_str(), prompt.seen_at), ("7.at.4000", None));
        // The turn says that this is another, and counted.
        model.replace(vec![listed(2, "blocked", 6000)], 7000);
        assert_eq!(watched(&model).key, "7.turn.2");

        // A turn that only the labels told of, before and during it.
        let hook = |state: &str, at: u64| {
            labels(json!({"tempest.status": state, "tempest.status-at": at.to_string(),
                "tempest.seen": "0"}))
        };
        let by_hook = |state: &str, at: u64| {
            terminal("t1", json!({"created_ms": 9, "labels": hook(state, at)}))
        };
        model.replace(vec![by_hook("working", 100)], 100);
        model.apply(&event("labels", "t1", json!({"labels": hook("idle", 200)})), 200);
        let finished = watched(&model);
        assert_eq!((&finished.doing, finished.seen_at), (&Doing::Finished, None));
        model.replace(vec![by_hook("idle", 200)], 300);
        assert_eq!(watched(&model), finished);
        model.apply(&event("labels", "t1", json!({"labels": hook("working", 400)})), 400);
        model.replace(vec![by_hook("idle", 500)], 600);
        assert_eq!(watched(&model).doing, Doing::Finished);
        assert_eq!(model.agents()["a1"].turn, Some(2));
    }

    #[test]
    fn a_turn_is_settled_once_it_is_counted() {
        let mut model = Model::default();
        model.replace(vec![terminal("t1", json!({"created_ms": 7}))], 50);
        let status = |state: &str| event("status", "t1", json!({"status": {"state": state}}));
        for (state, settling) in [("idle", false), ("working", false), ("idle", true)] {
            model.apply(&status(state), 100);
            assert_eq!(watched(&model).settling, settling, "{state}");
        }
        model.apply(&event("turn", "t1", json!({ "turn": 1 })), 101);
        let agent = watched(&model);
        assert_eq!((agent.settling, agent.doing, agent.since), (false, Doing::Finished, 100));
    }

    #[test]
    fn an_end_found_in_a_listing_has_the_time_it_ended() {
        let mut model = Model::default();
        let ended = json!({"created_ms": 7, "state": "finished", "finished_ms": 9000,
            "exit_code": 1, "reason": "exited"});
        model.replace(vec![terminal("t1", ended)], 10_000);
        assert_eq!(watched(&model).since, 9000);
    }

    #[test]
    fn a_status_left_in_the_labels_counts_a_turn_as_the_app_does() {
        let mut model = Model::default();
        model.replace(vec![terminal("t1", json!({}))], 0);
        let labels = |status: &str, at: u64| {
            json!({"labels": {
                "tempest": "1", "tempest.terminal": "a1", "tempest.kind": "claude",
                "tempest.workspace": "/w/one",
                "tempest.status": status, "tempest.status-at": at.to_string(),
            }})
        };
        model.apply(&event("labels", "t1", labels("working", 1000)), 1000);
        assert_eq!(status_of(&model), AgentStatus::Working);
        model.apply(&event("labels", "t1", labels("blocked:question", 2000)), 2000);
        assert_eq!(status_of(&model), AgentStatus::NeedsInput);
        assert_eq!(model.agents()["a1"].needs.as_deref(), Some("question"));
        model.apply(&event("labels", "t1", labels("working", 3000)), 3000);
        model.apply(&event("labels", "t1", labels("idle", 4000)), 4000);
        assert_eq!(status_of(&model), AgentStatus::FinishedUnseen);
        assert_eq!(model.agents()["a1"].status_since, Some(4000));
    }

    #[test]
    fn shells_are_terminals_and_strangers_are_nothing() {
        let mut model = Model::default();
        let mut shell = terminal("t1", json!({}));
        shell.labels.insert("tempest.kind".into(), "shell".into());
        shell.labels.insert("tempest.terminal".into(), "s1".into());
        let mut stranger = terminal("t2", json!({}));
        stranger.labels.remove("tempest");
        model.replace(vec![shell, stranger], 0);
        assert!(model.agents().is_empty());
        let terminals = model.plain_terminals();
        assert_eq!(terminals.keys().collect::<Vec<_>>(), ["s1"]);
        let shell = &terminals["s1"];
        assert_eq!((shell.kind.as_str(), shell.label.as_str()), ("shell", "Shell"));
        assert_eq!((shell.status, shell.reports_status), (AgentStatus::Idle, false));
        assert_eq!(shell.placement, None, "no saved tabs read yet");
        model.apply(&event("finished", "t1", json!({"exit_code": 2, "finished_ms": 50})), 60);
        let shell = &model.plain_terminals()["s1"];
        assert_eq!((shell.status, shell.exit_code), (AgentStatus::Exited, Some(2)));
    }

    fn worktree_one() -> KnownWorktree {
        KnownWorktree {
            id: "w1".into(),
            name: "one".into(),
            title: None,
            path: "/w/one".into(),
            repo_id: "r1".into(),
            repo_name: "repo".into(),
            repo_path: "/w/one".into(),
            host: None,
        }
    }

    fn box_app() -> HostFolders {
        HostFolders {
            folders: vec![HostFolder {
                machine: "box".into(),
                path: "/srv/app".into(),
                name: "app".into(),
                title: None,
                repo: None,
                branch: None,
            }],
            ..HostFolders::default()
        }
    }

    fn tabs(labels: &[(&str, &str)]) -> SavedTabs {
        let saved = |label: &str| SavedTab { label: label.into(), worktree: Some("/w/one".into()) };
        SavedTabs {
            tabs: labels.iter().map(|(id, label)| (id.to_string(), saved(label))).collect(),
            hidden: HashSet::new(),
        }
    }

    #[test]
    fn placement_is_what_the_session_manager_says() {
        let mut model = Model::default();
        let shown = terminal("t1", json!({}));
        let mut background = terminal("t2", json!({}));
        background.labels.insert("tempest.terminal".into(), "a2".into());
        let mut ended = terminal("t3", json!({"state": "finished"}));
        ended.labels.insert("tempest.terminal".into(), "a3".into());
        let mut elsewhere = terminal("t4", json!({}));
        elsewhere.labels.insert("tempest.terminal".into(), "a4".into());
        elsewhere.labels.insert("tempest.workspace".into(), "/not/known".into());
        model.replace(vec![shown, background, ended, elsewhere], 0);
        model.set_worktrees(vec![worktree_one()]);
        // a3 has a saved tab, but has ended: Tempest would give that tab a
        // new terminal, so none shows a3.
        model.set_tabs(Some(tabs(&[("a1", "Fixing the build"), ("a3", "Ended")])));
        let agents = model.agents();
        let placement = |id: &str| agents[id].placement;
        assert_eq!(placement("a1"), Some(Placement::InTab));
        assert_eq!(placement("a2"), Some(Placement::NoTab));
        assert_eq!(placement("a3"), Some(Placement::Orphaned));
        assert_eq!(placement("a4"), Some(Placement::Orphaned));
        // The tab's title is the label; without a tab, Claude's own.
        assert_eq!(agents["a1"].label, "Fixing the build");
        assert_eq!(agents["a2"].label, "Claude");
        // Unreadable saved tabs: not known, rather than guessed.
        model.set_tabs(None);
        assert_eq!(model.agents()["a1"].placement, None);
    }

    #[test]
    fn saved_tabs_come_from_every_window_and_are_only_read() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("session-state.json");
        assert_eq!(SavedTabs::read(&file), Some(SavedTabs::default()), "never saved: no tabs");
        let leaf = |id: &str, label: &str| {
            json!({ "type": "leaf", "pane": { "selectedTabIndex": 0, "tabs": [
                { "kind": "claude", "label": label, "terminalId": id },
            ] } })
        };
        let state = json!({
            "version": 1,
            "workspaces": { "/w/one": { "workspacePath": "/w/one", "paneTree": leaf("a1", "Main") } },
            "hiddenWorkspacePaths": ["/w/two"],
            "windows": [{ "id": "x", "workspacePath": "/w/one", "detached": true,
                          "paneTree": leaf("a2", "Detached") }],
        });
        let saved = SavedTabs::of(&serde_json::from_value(state.clone()).unwrap());
        std::fs::write(&file, state.to_string()).unwrap();
        // "/w/one" is not on this disk: Tempest would not restore its tabs.
        assert_eq!(SavedTabs::read(&file).unwrap().tabs.len(), 0);
        let tab = |id: &str| saved.tabs.get(id).cloned().unwrap_or_default();
        let one = Some("/w/one".to_owned());
        assert_eq!(tab("a1"), SavedTab { label: "Main".into(), worktree: one.clone() });
        assert_eq!(tab("a2"), SavedTab { label: "Detached".into(), worktree: one });
        assert!(saved.hidden.contains("/w/two"));
        // A file from a later Tempest, which this one would ignore.
        std::fs::write(&file, json!({ "version": 99 }).to_string()).unwrap();
        assert_eq!(SavedTabs::read(&file), None);
        // A file it cannot read is left where it is, for the app to deal with.
        std::fs::write(&file, "{ not json").unwrap();
        assert_eq!(SavedTabs::read(&file), None);
        assert!(file.exists());
    }

    #[test]
    fn a_worktrees_dot_counts_only_running_terminals_that_report() {
        let mut model = Model::default();
        // Never reported: idle, but no dot in the sidebar.
        let quiet = terminal("t1", json!({}));
        let mut ended = terminal("t2", json!({"state": "finished", "turn": 3}));
        ended.labels.insert("tempest.terminal".into(), "a2".into());
        model.replace(vec![quiet, ended], 0);
        model.set_worktrees(vec![worktree_one()]);
        let agents = model.agents();
        assert_eq!(agents["a1"].reports_status, Some(false));
        let worktree = &model.view().worktrees[0];
        assert_eq!(worktree.dot, None);
        // The agents' summary still counts every agent, as it always has.
        assert_eq!(worktree.status, Some(AgentStatus::Idle));

        // A shell whose program reports counts, as in the sidebar.
        let mut shell = terminal("t3", json!({"status": {"state": "working"}}));
        shell.labels.insert("tempest.terminal".into(), "s1".into());
        shell.labels.insert("tempest.kind".into(), "shell".into());
        model.replace(vec![terminal("t1", json!({"status": {"state": "idle"}})), shell], 0);
        let View { terminals, worktrees, .. } = model.view();
        assert!(terminals["s1"].reports_status);
        let worktree = &worktrees[0];
        assert_eq!(worktree.dot, Some(AgentStatus::Working));
        assert_eq!(worktree.status, Some(AgentStatus::Idle), "agents only");
    }

    #[test]
    fn host_folders_are_worktrees_under_their_machine() {
        let mut model = Model::default();
        let mut remote = terminal("box/t1", json!({"status": {"state": "working"}}));
        remote.labels.insert("tempest.workspace".into(), "ssh://box/srv/app".into());
        let mut shell = terminal("box/t2", json!({}));
        shell.labels.insert("tempest.workspace".into(), "ssh://box/srv/app".into());
        shell.labels.insert("tempest.terminal".into(), "s1".into());
        shell.labels.insert("tempest.kind".into(), "shell".into());
        model.replace(vec![remote, shell], 0);
        model.set_worktrees(vec![worktree_one()]);
        model.set_host_folders(box_app());
        model.set_tabs(Some(SavedTabs {
            hidden: HashSet::from(["/w/one".to_owned()]),
            ..SavedTabs::default()
        }));
        let View { agents, terminals, worktrees } = model.view();
        assert_eq!(worktrees.len(), 2);
        assert!(worktrees[0].hidden && worktrees[0].host.is_none());
        let folder = &worktrees[1];
        assert_eq!(
            (folder.id.as_str(), folder.repo_id.as_str(), folder.repo_name.as_str()),
            ("ssh://box/srv/app", "ssh://box", "box")
        );
        assert_eq!((folder.host.as_deref(), folder.hidden), (Some("box"), false));
        assert_eq!(
            (folder.status, folder.dot),
            (Some(AgentStatus::Working), Some(AgentStatus::Working))
        );
        assert_eq!(agents["a1"].worktree_id.as_deref(), Some("ssh://box/srv/app"));
        assert_eq!(agents["a1"].worktree_name.as_deref(), Some("app"));
        assert_eq!(terminals["s1"].host.as_deref(), Some("box"));
        // Running there with no tab: in the background, not orphaned.
        assert_eq!(terminals["s1"].placement, Some(Placement::NoTab));
    }

    #[test]
    fn a_terminal_on_a_host_belongs_only_to_a_folder_there() {
        let mut model = Model::default();
        let mut here_folder = terminal("box/t1", json!({}));
        here_folder.labels.insert("tempest.workspace".into(), "/w/one".into());
        let mut other_host = terminal("box/t2", json!({}));
        other_host.labels.insert("tempest.terminal".into(), "a2".into());
        other_host.labels.insert("tempest.workspace".into(), "ssh://elsewhere/w".into());
        let mut its_host = terminal("box/t3", json!({}));
        its_host.labels.insert("tempest.terminal".into(), "a3".into());
        its_host.labels.insert("tempest.workspace".into(), "ssh://box/srv/app".into());
        model.replace(vec![here_folder, other_host, its_host], 0);
        let agents = model.agents();
        assert_eq!(agents.keys().collect::<Vec<_>>(), ["a3"]);
        assert_eq!(agents["a3"].host.as_deref(), Some("box"));
    }

    #[test]
    fn the_live_terminal_wins_an_id_and_a_question_decides_a_worktrees_status() {
        let mut model = Model::default();
        let old = terminal("t1", json!({"state": "finished", "created_ms": 50}));
        let live = terminal("t2", json!({"created_ms": 20, "status": {"state": "blocked"}}));
        let mut other = terminal("t3", json!({"status": {"state": "working"}}));
        other.labels.insert("tempest.terminal".into(), "a2".into());
        model.replace(vec![old, live, other], 0);
        model.set_worktrees(vec![KnownWorktree {
            title: None,
            id: "w1".into(),
            name: "one".into(),
            path: "/w/one".into(),
            repo_id: "r1".into(),
            repo_name: "repo".into(),
            repo_path: "/w/one".into(),
            host: None,
        }]);
        let agents = model.agents();
        assert_eq!(agents["a1"].status, AgentStatus::NeedsInput);
        assert_eq!(agents["a1"].worktree_id.as_deref(), Some("w1"));
        assert_eq!(model.view().worktrees[0].status, Some(AgentStatus::NeedsInput));
    }

    #[test]
    fn a_worktree_is_working_while_any_of_its_agents_is() {
        let mut model = Model::default();
        let done = terminal("t1", json!({"turn": 2, "status": {"state": "done"}}));
        let mut busy = terminal("t2", json!({"status": {"state": "working"}}));
        busy.labels.insert("tempest.terminal".into(), "a2".into());
        model.replace(vec![done, busy], 0);
        model.set_worktrees(vec![KnownWorktree {
            title: None,
            id: "w1".into(),
            name: "one".into(),
            path: "/w/one".into(),
            repo_id: "r1".into(),
            repo_name: "repo".into(),
            repo_path: "/w/one".into(),
            host: None,
        }]);
        let agents = model.agents();
        assert_eq!(agents["a1"].status, AgentStatus::FinishedUnseen);
        assert_eq!(agents["a2"].status, AgentStatus::Working);
        assert_eq!(model.view().worktrees[0].status, Some(AgentStatus::Working));

        // Antigravity cannot say it is at a prompt, so its "working" does
        // not hide the finished turn.
        let done = terminal("t1", json!({"turn": 2, "status": {"state": "done"}}));
        let mut busy = terminal("t2", json!({"status": {"state": "working"}}));
        busy.labels.insert("tempest.terminal".into(), "a2".into());
        busy.labels.insert("tempest.kind".into(), "antigravity".into());
        model.replace(vec![done, busy], 0);
        let agents = model.agents();
        assert_eq!(agents["a2"].status, AgentStatus::Working);
        assert_eq!(model.view().worktrees[0].status, Some(AgentStatus::FinishedUnseen));
    }

    #[test]
    fn one_id_is_either_an_agent_or_a_terminal() {
        let mut model = Model::default();
        let ended = terminal("t1", json!({"state": "finished", "created_ms": 50}));
        let mut shell = terminal("t2", json!({"created_ms": 20}));
        shell.labels.insert("tempest.kind".into(), "shell".into());
        model.replace(vec![ended, shell], 0);
        let View { agents, terminals, .. } = model.view();
        assert!(agents.is_empty(), "the live shell wins the id");
        assert!(model.watched().is_empty(), "and its agent is nobody's news");
        assert_eq!(terminals.keys().collect::<Vec<_>>(), ["a1"]);
    }

    #[test]
    fn a_local_tab_never_shows_a_terminal_on_a_host() {
        let mut model = Model::default();
        let mut remote = terminal("box/t1", json!({}));
        remote.labels.insert("tempest.workspace".into(), "ssh://box/srv/app".into());
        model.replace(vec![remote], 0);
        model.set_host_folders(box_app());
        model.set_tabs(Some(tabs(&[("a1", "Local tab")])));
        let agent = &model.agents()["a1"];
        assert_eq!((agent.placement, agent.label.as_str()), (Some(Placement::NoTab), "Claude"));
        // Its own folder's tab does.
        let mut saved = tabs(&[("a1", "On the box")]);
        saved.tabs.get_mut("a1").unwrap().worktree = Some("ssh://box/srv/app".into());
        model.set_tabs(Some(saved));
        let agent = &model.agents()["a1"];
        assert_eq!((agent.placement, agent.label.as_str()), (Some(Placement::InTab), "On the box"));
    }

    #[test]
    fn tabs_of_a_deleted_worktree_are_not_restored() {
        let dir = tempfile::tempdir().unwrap();
        let kept = dir.path().join("kept");
        std::fs::create_dir(&kept).unwrap();
        let (kept, gone) = (kept.to_str().unwrap(), dir.path().join("gone"));
        let gone = gone.to_str().unwrap();
        let leaf = |id: &str| {
            json!({ "type": "leaf", "pane": { "selectedTabIndex": 0, "tabs": [
                { "kind": "claude", "label": id, "terminalId": id },
            ] } })
        };
        let state = json!({
            "version": 1,
            "workspaces": {
                kept: { "workspacePath": kept, "paneTree": leaf("a1") },
                gone: { "workspacePath": gone, "paneTree": leaf("a2") },
                "ssh://box/srv": { "workspacePath": "ssh://box/srv", "paneTree": leaf("a3") },
            },
            "windows": [{ "id": "x", "workspacePath": gone, "detached": true,
                          "paneTree": leaf("a4") }],
        });
        let file = dir.path().join("session-state.json");
        std::fs::write(&file, state.to_string()).unwrap();
        let saved = SavedTabs::read(&file).unwrap();
        let mut ids: Vec<_> = saved.tabs.keys().map(String::as_str).collect();
        ids.sort();
        assert_eq!(ids, ["a1", "a3"], "a host folder cannot be looked for, so it stays");
    }

    #[test]
    fn having_reported_outlives_the_report() {
        let mut model = Model::default();
        model.replace(vec![terminal("t1", json!({}))], 0);
        assert_eq!(model.agents()["a1"].reports_status, Some(false));
        model.apply(&event("status", "t1", json!({"status": {"state": "working"}})), 100);
        model.apply(&event("lost", "t1", json!({})), 150);
        assert_eq!(model.agents()["a1"].reports_status, Some(true));
        model.apply(&event("finished", "t1", json!({"exit_code": 0})), 200);
        assert_eq!(model.agents()["a1"].reports_status, Some(true));
        // A fresh listing of the same terminal keeps it.
        let mut ended = terminal("t1", json!({"state": "finished"}));
        ended.status = None;
        model.replace(vec![ended], 0);
        assert_eq!(model.agents()["a1"].reports_status, Some(true));
        assert_eq!(model.view().worktrees.len(), 0);
    }

    #[test]
    fn host_folders_sit_where_the_sidebar_lists_them() {
        let folder = |path: &str, repo: Option<&str>| HostFolder {
            machine: "box".into(),
            path: path.into(),
            name: path.rsplit('/').next().unwrap().into(),
            title: None,
            repo: repo.map(str::to_owned),
            branch: None,
        };
        let repo = |path: &str, local: Option<&str>| tempest_core::hosts::HostRepo {
            machine: "box".into(),
            path: path.into(),
            name: format!("{path} there"),
            local_repo: local.map(str::to_owned),
            origin: None,
            managed: false,
        };
        let hosts = HostFolders {
            folders: vec![
                folder("/plain", None),
                folder("/linked-wt", Some("/linked")),
                folder("/own-wt", Some("/own")),
                folder("/stale-wt", Some("/stale")),
            ],
            // "/stale" is linked to a repository this Mac no longer has.
            repos: vec![
                repo("/linked", Some("/w/one")),
                repo("/own", None),
                repo("/stale", Some("/gone")),
            ],
            ..HostFolders::default()
        };
        let mut model = Model::default();
        model.set_host_folders(hosts);
        model.set_worktrees(vec![worktree_one()]);
        let worktrees = model.view().worktrees;
        let repo_of = |path: &str| {
            let worktree = worktrees.iter().find(|w| w.path == format!("ssh://box{path}")).unwrap();
            (worktree.repo_id.as_str(), worktree.repo_name.as_str(), worktree.host.as_deref())
        };
        assert_eq!(repo_of("/plain"), ("ssh://box", "box", Some("box")));
        assert_eq!(repo_of("/linked-wt"), ("r1", "repo", Some("box")), "with this Mac's own");
        assert_eq!(repo_of("/own-wt"), ("ssh://box/own", "/own there", Some("box")));
        assert_eq!(repo_of("/stale-wt"), ("ssh://box/stale", "/stale there", Some("box")));
    }
}
