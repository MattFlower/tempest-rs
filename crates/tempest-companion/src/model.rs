//! What herdr-core says about Tempest's terminals, turned into the
//! phone's terms: agents with a status, and worktrees with a summary.
//!
//! This is where labels are read, so that no phone ever reads them. The
//! rules are the app's (`app_view/agents.rs`): the status word and turns
//! go through `Activity::from_report`, a status the hook could only leave
//! in the labels counts a turn as the app counts it, and a terminal on an
//! SSH host belongs only to a folder on that same host.

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;
use tempest_core::attention::Activity;
use tempest_hc::{HcEvent, HcTerminal, labels};

use crate::api::{Agent, AgentKind, AgentStatus, Worktree};

/// A worktree Tempest knows, before its summary is worked out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnownWorktree {
    pub id: String,
    pub name: String,
    pub path: String,
    pub repo_id: String,
    pub repo_name: String,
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

#[derive(Default)]
pub struct Model {
    /// By herdr-core address (`t7`, or `host/t7` on another machine).
    terminals: HashMap<String, Tracked>,
    worktrees: Vec<KnownWorktree>,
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

    /// Every agent, by id. Where two terminals carry one id, the live one
    /// wins, then the newer.
    pub fn agents(&self) -> BTreeMap<String, Agent> {
        let mut chosen: BTreeMap<String, (&Tracked, Agent)> = BTreeMap::new();
        for tracked in self.terminals.values() {
            let Some(agent) = self.agent(tracked) else {
                continue;
            };
            let better = match chosen.get(&agent.id) {
                None => true,
                Some((other, _)) => {
                    let key = |t: &Tracked| (t.terminal.is_live(), t.terminal.created_ms);
                    key(tracked) > key(other)
                }
            };
            if better {
                chosen.insert(agent.id.clone(), (tracked, agent));
            }
        }
        chosen.into_iter().map(|(id, (_, agent))| (id, agent)).collect()
    }

    fn agent(&self, tracked: &Tracked) -> Option<Agent> {
        let terminal = &tracked.terminal;
        let label = |key: &str| terminal.labels.get(key).filter(|value| !value.is_empty());
        if label(labels::OWNER).map(String::as_str) != Some("1") {
            return None;
        }
        let id = label(labels::TERMINAL)?.clone();
        let kind = tempest_control::types::AgentKind::parse(label(labels::KIND)?)?;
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
        let reported = terminal.reported_state();
        let status = if !terminal.is_live() {
            AgentStatus::Exited
        } else {
            let seen = label(labels::SEEN).and_then(|seen| seen.parse().ok()).unwrap_or(0);
            match Activity::from_report(reported, terminal.turn + tracked.extra_turns, seen) {
                Some(Activity::NeedsInput) => AgentStatus::NeedsInput,
                Some(Activity::Working) => AgentStatus::Working,
                Some(Activity::DoneUnseen) => AgentStatus::FinishedUnseen,
                Some(Activity::Idle) | None => AgentStatus::Idle,
            }
        };
        let needs = (status == AgentStatus::NeedsInput).then(|| self.needs(tracked)).flatten();
        let labelled_is_later = terminal.labelled_state().is_some_and(|(at, _)| {
            terminal.status.is_none() || at > terminal.status_ms.unwrap_or(0)
        });
        let status_since = if labelled_is_later && terminal.is_live() {
            Some(tracked.labelled_at).filter(|at| *at > 0)
        } else {
            terminal.status_ms
        };
        let worktree = self.worktrees.iter().find(|worktree| worktree.path == worktree_path);
        Some(Agent {
            id,
            kind: AgentKind::of(kind),
            label: label(labels::LABEL).cloned().unwrap_or_else(|| kind.default_label().to_owned()),
            status,
            needs,
            status_since,
            worktree_id: worktree.map(|worktree| worktree.id.clone()),
            worktree_name: worktree.map(|worktree| worktree.name.clone()).or_else(|| {
                worktree_path.rsplit('/').find(|part| !part.is_empty()).map(str::to_owned)
            }),
            worktree_path,
            host,
            parent_id: label(labels::PARENT).cloned(),
            created_at: Some(terminal.created_ms).filter(|ms| *ms > 0),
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

    /// The worktrees, each with one status for its agents
    /// (`AgentStatus::urgency`).
    pub fn worktrees(&self, agents: &BTreeMap<String, Agent>) -> Vec<Worktree> {
        self.worktrees
            .iter()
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
    fn shells_and_strangers_are_not_agents() {
        let mut model = Model::default();
        let mut shell = terminal("t1", json!({}));
        shell.labels.insert("tempest.kind".into(), "shell".into());
        let mut stranger = terminal("t2", json!({}));
        stranger.labels.remove("tempest");
        model.replace(vec![shell, stranger]);
        assert!(model.agents().is_empty());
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
        }]);
        let agents = model.agents();
        assert_eq!(agents["a1"].status, AgentStatus::NeedsInput);
        assert_eq!(agents["a1"].worktree_id.as_deref(), Some("w1"));
        assert_eq!(model.worktrees(&agents)[0].status, Some(AgentStatus::NeedsInput));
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
        }]);
        let agents = model.agents();
        assert_eq!(agents["a1"].status, AgentStatus::FinishedUnseen);
        assert_eq!(agents["a2"].status, AgentStatus::Working);
        assert_eq!(model.worktrees(&agents)[0].status, Some(AgentStatus::Working));

        // Antigravity cannot say it is at a prompt, so its "working" does
        // not hide the finished turn.
        let done = terminal("t1", json!({"turn": 2, "status": {"state": "done"}}));
        let mut busy = terminal("t2", json!({"status": {"state": "working"}}));
        busy.labels.insert("tempest.terminal".into(), "a2".into());
        busy.labels.insert("tempest.kind".into(), "antigravity".into());
        model.replace(vec![done, busy]);
        let agents = model.agents();
        assert_eq!(agents["a2"].status, AgentStatus::Working);
        assert_eq!(model.worktrees(&agents)[0].status, Some(AgentStatus::FinishedUnseen));
    }
}
