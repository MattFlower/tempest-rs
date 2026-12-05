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
use tempest_core::attention::{Activity, reports_needing_input};
use tempest_core::hosts::HostFolder;
use tempest_core::session_state::SessionState;
use tempest_hc::{HcEvent, HcTerminal, labels};

use crate::api::{Agent, AgentKind, AgentStatus, Placement, Terminal, Worktree};

/// A worktree Tempest knows, before its summary is worked out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnownWorktree {
    pub id: String,
    pub name: String,
    pub path: String,
    pub repo_id: String,
    pub repo_name: String,
    /// The machine, for a folder on an SSH host.
    pub host: Option<String>,
}

impl KnownWorktree {
    /// A folder on an SSH host, which has no repository: it sits under its
    /// machine, as in the sidebar.
    pub fn of_host_folder(folder: &HostFolder) -> Option<KnownWorktree> {
        let path = tempest_core::hosts::host_path(&folder.machine, &folder.path)?;
        Some(KnownWorktree {
            id: path.clone(),
            name: folder.name.clone(),
            path,
            repo_id: format!("ssh://{}", folder.machine),
            repo_name: folder.machine.clone(),
            host: Some(folder.machine.clone()),
        })
    }
}

/// What the app saved of its tabs: which terminals a tab shows, and what
/// the tab is called. Detached windows count as much as the main one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SavedTabs {
    /// The tab's label, by the terminal id it shows.
    pub labels: HashMap<String, String>,
    /// Worktrees hidden from the sidebar.
    pub hidden: HashSet<String>,
}

impl SavedTabs {
    /// Read the app's `session-state.json`. With no file the app has saved
    /// no tabs; a file that cannot be read gives `None`. Only reads: the
    /// file is the app's, and is never moved or rewritten from here.
    pub fn read(file: &Path) -> Option<SavedTabs> {
        let bytes = match std::fs::read(file) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Some(SavedTabs::default());
            }
            Err(_) => return None,
        };
        let state: SessionState = serde_json::from_slice(&bytes).ok()?;
        Some(SavedTabs::of(&state))
    }

    pub fn of(state: &SessionState) -> SavedTabs {
        let trees =
            state.worktrees.values().map(|worktree| &worktree.pane_tree).chain(
                state.windows.iter().flatten().filter_map(|window| window.pane_tree.as_ref()),
            );
        let labels = trees
            .flat_map(|tree| tree.tabs())
            .filter_map(|tab| Some((tab.terminal_id.clone()?, tab.label.clone())))
            .collect();
        let hidden = state.hidden_worktree_paths.iter().flatten().cloned().collect();
        SavedTabs { labels, hidden }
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
}

impl Tracked {
    fn new(terminal: HcTerminal) -> Tracked {
        let labelled_at = terminal.labelled_state().map_or(0, |(at, _)| at);
        Tracked { terminal, extra_turns: 0, labelled_at }
    }
}

/// What agents and plain terminals have alike.
struct Common {
    id: String,
    kind: String,
    /// The saved tab's label, else the one given at launch.
    label: Option<String>,
    status: AgentStatus,
    reports_status: bool,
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
    /// Folders on SSH hosts, from `hosts.json`.
    host_folders: Vec<KnownWorktree>,
    /// `None` until read, or when the app's file could not be.
    tabs: Option<SavedTabs>,
}

impl Model {
    /// Start again from a fresh listing.
    pub fn replace(&mut self, terminals: Vec<HcTerminal>) {
        self.terminals = terminals
            .into_iter()
            .map(|terminal| (terminal.address.clone(), Tracked::new(terminal)))
            .collect();
    }

    pub fn set_worktrees(&mut self, worktrees: Vec<KnownWorktree>) {
        self.worktrees = worktrees;
    }

    pub fn set_host_folders(&mut self, folders: &[HostFolder]) {
        self.host_folders = folders.iter().filter_map(KnownWorktree::of_host_folder).collect();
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
        let Some(address) = event.terminal.as_deref() else {
            return;
        };
        if event.kind == "created" {
            if let Ok(terminal) = serde_json::from_value::<HcTerminal>(event.data.clone()) {
                self.terminals.insert(address.to_owned(), Tracked::new(terminal));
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
        let terminal = &mut tracked.terminal;
        match event.kind.as_str() {
            "status" => {
                terminal.status = serde_json::from_value(event.data["status"].clone()).ok();
                terminal.status_ms = Some(now);
            }
            "turn" => {
                if let Some(turn) = event.data["turn"].as_u64() {
                    terminal.turn = turn;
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
                    if was.as_deref() == Some("working") && !matches!(state, "working" | "blocked")
                    {
                        tracked.extra_turns += 1;
                    }
                }
            }
            "finished" => {
                terminal.state = "finished".into();
                terminal.status = None;
                terminal.exit_code = event.data["exit_code"].as_i64().map(|code| code as i32);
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
        self.choose(|tracked| {
            let agent = self.agent(tracked)?;
            Some((agent.id.clone(), agent))
        })
    }

    /// Every terminal that runs no coding agent, by id.
    pub fn plain_terminals(&self) -> BTreeMap<String, Terminal> {
        self.choose(|tracked| {
            let terminal = self.plain_terminal(tracked)?;
            Some((terminal.id.clone(), terminal))
        })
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
        let seen = label(labels::SEEN).and_then(|seen| seen.parse().ok()).unwrap_or(0);
        let activity = Activity::from_report(
            terminal.reported_state(),
            terminal.turn + tracked.extra_turns,
            seen,
        );
        let status = if !terminal.is_live() {
            AgentStatus::Exited
        } else {
            activity.map_or(AgentStatus::Idle, AgentStatus::of)
        };
        let labelled_is_later = terminal.labelled_state().is_some_and(|(at, _)| {
            terminal.status.is_none() || at > terminal.status_ms.unwrap_or(0)
        });
        let status_since = if labelled_is_later && terminal.is_live() {
            Some(tracked.labelled_at).filter(|at| *at > 0)
        } else {
            terminal.status_ms
        };
        let worktree = self.known().find(|worktree| worktree.path == worktree_path);
        let saved = self.tabs.as_ref();
        let placement = saved.map(|tabs| {
            if tabs.labels.contains_key(&id) {
                Placement::InTab
            } else if terminal.is_live() && worktree.is_some() {
                Placement::NoTab
            } else {
                Placement::Orphaned
            }
        });
        let tab_label = saved
            .and_then(|tabs| tabs.labels.get(&id))
            .filter(|label| !label.trim().is_empty())
            .cloned();
        Some(Common {
            kind: label(labels::KIND).cloned().unwrap_or_default(),
            label: tab_label.or_else(|| label(labels::LABEL).cloned()),
            status,
            reports_status: activity.is_some(),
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

    fn agent(&self, tracked: &Tracked) -> Option<Agent> {
        let common = self.common(tracked)?;
        let kind = tempest_control::types::AgentKind::parse(&common.kind)?;
        let needs =
            (common.status == AgentStatus::NeedsInput).then(|| self.needs(tracked)).flatten();
        let parent = tracked.terminal.labels.get(labels::PARENT).filter(|value| !value.is_empty());
        Some(Agent {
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
        })
    }

    fn plain_terminal(&self, tracked: &Tracked) -> Option<Terminal> {
        let common = self.common(tracked)?;
        if tempest_control::types::AgentKind::parse(&common.kind).is_some() {
            return None;
        }
        Some(Terminal {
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
        })
    }

    /// What a blocked agent waits on, from whichever report is the later.
    fn needs(&self, tracked: &Tracked) -> Option<String> {
        let terminal = &tracked.terminal;
        let labelled = terminal
            .labels
            .get(labels::STATUS)
            .and_then(|status| status.split_once(':').map(|(_, kind)| kind.to_owned()));
        let own = terminal.status.as_ref().and_then(|status| status.kind.clone());
        let labelled_is_later = terminal.labelled_state().is_some_and(|(at, _)| {
            terminal.status.is_none() || at > terminal.status_ms.unwrap_or(0)
        });
        if labelled_is_later { labelled } else { own }.filter(|kind| !kind.is_empty())
    }

    /// The worktrees and host folders, each with the dot the sidebar gives
    /// it: `Activity::summary` over its running agents and terminals that
    /// report a status.
    pub fn worktrees(
        &self,
        agents: &BTreeMap<String, Agent>,
        terminals: &BTreeMap<String, Terminal>,
    ) -> Vec<Worktree> {
        let hidden = self.tabs.as_ref().map(|tabs| &tabs.hidden);
        self.known()
            .map(|known| {
                let of_agents = agents
                    .values()
                    .filter(|agent| agent.worktree_path == known.path)
                    .filter(|agent| agent.reports_status == Some(true))
                    .map(|agent| (agent.status, agent.kind.reports_needing_input()));
                let of_terminals = terminals
                    .values()
                    .filter(|terminal| terminal.worktree_path == known.path)
                    .filter(|terminal| terminal.reports_status)
                    .map(|terminal| (terminal.status, reports_needing_input(&terminal.kind)));
                let status = Activity::summary(
                    of_agents
                        .chain(of_terminals)
                        .filter_map(|(status, asks)| Some((status.activity()?, asks))),
                )
                .map(AgentStatus::of);
                Worktree {
                    id: known.id.clone(),
                    name: known.name.clone(),
                    path: known.path.clone(),
                    repo_id: known.repo_id.clone(),
                    repo_name: known.repo_name.clone(),
                    status,
                    host: known.host.clone(),
                    hidden: hidden.is_some_and(|hidden| hidden.contains(&known.path)),
                }
            })
            .collect()
    }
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
        model.replace(vec![terminal("t1", json!({}))]);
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

    #[test]
    fn a_status_left_in_the_labels_counts_a_turn_as_the_app_does() {
        let mut model = Model::default();
        model.replace(vec![terminal("t1", json!({}))]);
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
        model.replace(vec![shell, stranger]);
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
            path: "/w/one".into(),
            repo_id: "r1".into(),
            repo_name: "repo".into(),
            host: None,
        }
    }

    fn tabs(labels: &[(&str, &str)]) -> SavedTabs {
        SavedTabs {
            labels: labels.iter().map(|(id, label)| (id.to_string(), label.to_string())).collect(),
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
        model.replace(vec![shown, background, ended, elsewhere]);
        model.set_worktrees(vec![worktree_one()]);
        model.set_tabs(Some(tabs(&[("a1", "Fixing the build")])));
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
        std::fs::write(&file, state.to_string()).unwrap();
        let saved = SavedTabs::read(&file).unwrap();
        assert_eq!(saved.labels.get("a1").map(String::as_str), Some("Main"));
        assert_eq!(saved.labels.get("a2").map(String::as_str), Some("Detached"));
        assert!(saved.hidden.contains("/w/two"));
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
        model.replace(vec![quiet, ended]);
        model.set_worktrees(vec![worktree_one()]);
        let agents = model.agents();
        assert_eq!(agents["a1"].reports_status, Some(false));
        assert_eq!(model.worktrees(&agents, &BTreeMap::new())[0].status, None);

        // A shell whose program reports counts, as in the sidebar.
        let mut shell = terminal("t3", json!({"status": {"state": "working"}}));
        shell.labels.insert("tempest.terminal".into(), "s1".into());
        shell.labels.insert("tempest.kind".into(), "shell".into());
        model.replace(vec![terminal("t1", json!({"status": {"state": "idle"}})), shell]);
        let (agents, terminals) = (model.agents(), model.plain_terminals());
        assert!(terminals["s1"].reports_status);
        assert_eq!(model.worktrees(&agents, &terminals)[0].status, Some(AgentStatus::Working));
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
        model.replace(vec![remote, shell]);
        model.set_worktrees(vec![worktree_one()]);
        model.set_host_folders(&[HostFolder {
            machine: "box".into(),
            path: "/srv/app".into(),
            name: "app".into(),
            repo: None,
            branch: None,
        }]);
        model.set_tabs(Some(SavedTabs {
            hidden: HashSet::from(["/w/one".to_owned()]),
            ..SavedTabs::default()
        }));
        let (agents, terminals) = (model.agents(), model.plain_terminals());
        let worktrees = model.worktrees(&agents, &terminals);
        assert_eq!(worktrees.len(), 2);
        assert!(worktrees[0].hidden && worktrees[0].host.is_none());
        let folder = &worktrees[1];
        assert_eq!(
            (folder.id.as_str(), folder.repo_id.as_str(), folder.repo_name.as_str()),
            ("ssh://box/srv/app", "ssh://box", "box")
        );
        assert_eq!((folder.host.as_deref(), folder.hidden), (Some("box"), false));
        assert_eq!(folder.status, Some(AgentStatus::Working));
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
        model.replace(vec![here_folder, other_host, its_host]);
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
        model.replace(vec![old, live, other]);
        model.set_worktrees(vec![KnownWorktree {
            id: "w1".into(),
            name: "one".into(),
            path: "/w/one".into(),
            repo_id: "r1".into(),
            repo_name: "repo".into(),
            host: None,
        }]);
        let agents = model.agents();
        assert_eq!(agents["a1"].status, AgentStatus::NeedsInput);
        assert_eq!(agents["a1"].worktree_id.as_deref(), Some("w1"));
        assert_eq!(
            model.worktrees(&agents, &BTreeMap::new())[0].status,
            Some(AgentStatus::NeedsInput)
        );
    }

    #[test]
    fn a_worktree_is_working_while_any_of_its_agents_is() {
        let mut model = Model::default();
        let done = terminal("t1", json!({"turn": 2, "status": {"state": "done"}}));
        let mut busy = terminal("t2", json!({"status": {"state": "working"}}));
        busy.labels.insert("tempest.terminal".into(), "a2".into());
        model.replace(vec![done, busy]);
        model.set_worktrees(vec![KnownWorktree {
            id: "w1".into(),
            name: "one".into(),
            path: "/w/one".into(),
            repo_id: "r1".into(),
            repo_name: "repo".into(),
            host: None,
        }]);
        let agents = model.agents();
        assert_eq!(agents["a1"].status, AgentStatus::FinishedUnseen);
        assert_eq!(agents["a2"].status, AgentStatus::Working);
        assert_eq!(
            model.worktrees(&agents, &BTreeMap::new())[0].status,
            Some(AgentStatus::Working)
        );

        // Antigravity cannot say it is at a prompt, so its "working" does
        // not hide the finished turn.
        let done = terminal("t1", json!({"turn": 2, "status": {"state": "done"}}));
        let mut busy = terminal("t2", json!({"status": {"state": "working"}}));
        busy.labels.insert("tempest.terminal".into(), "a2".into());
        busy.labels.insert("tempest.kind".into(), "antigravity".into());
        model.replace(vec![done, busy]);
        let agents = model.agents();
        assert_eq!(agents["a2"].status, AgentStatus::Working);
        assert_eq!(
            model.worktrees(&agents, &BTreeMap::new())[0].status,
            Some(AgentStatus::FinishedUnseen)
        );
    }
}
