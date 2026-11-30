//! Coding agents in the main window: what to run for an agent tab, and the
//! activity dots, which follow the status each agent's hooks report to
//! herdr-core.

use std::collections::BTreeMap;

use gpui_kit::{Context, Hsla};
use tempest_core::agents::{AgentLauncher, ClaudeParams};
use tempest_core::config::PathResolver;
use tempest_core::pane::PaneTab;
use tempest_core::types::PaneTabKind;
use tempest_hc::{HcEvent, HcTerminal};
use tempest_term::hosted::{LABEL_KIND, LABEL_TERMINAL, LABEL_WORKSPACE};

use super::AppView;
use crate::theme;

/// The turn the user last looked at, kept with the terminal in herdr-core
/// so it survives the app.
const LABEL_SEEN: &str = "tempest.seen";
const LABEL_SESSION: &str = "tempest.session";

/// What an agent is doing, most urgent first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Activity {
    /// Waiting on the user: a permission prompt or a question.
    NeedsInput,
    /// Finished a turn the user has not looked at yet.
    DoneUnseen,
    Working,
    Idle,
}

impl Activity {
    pub(super) fn color(self) -> Hsla {
        match self {
            Activity::NeedsInput => theme::red(),
            Activity::DoneUnseen => theme::blue(),
            Activity::Working => theme::green(),
            Activity::Idle => theme::overlay(),
        }
    }
}

/// What herdr-core says about one of Tempest's terminals.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Hosted {
    pub address: String,
    pub workspace: String,
    pub kind: String,
    /// The reported status word, if the program reports one.
    pub state: Option<String>,
    /// Counts the turns the agent has finished.
    pub turn: u64,
    /// The turn count when the user last looked.
    pub seen_turn: u64,
    /// The agent's own session id, for resuming.
    pub session: Option<String>,
}

impl Hosted {
    fn from_terminal(terminal: &HcTerminal) -> Option<(String, Hosted)> {
        let label = |key: &str| terminal.labels.get(key).cloned();
        let hosted = Hosted {
            address: terminal.address.clone(),
            workspace: label(LABEL_WORKSPACE).unwrap_or_default(),
            kind: label(LABEL_KIND).unwrap_or_default(),
            state: terminal.status.as_ref().map(|status| status.state.clone()),
            turn: terminal.turn,
            seen_turn: label(LABEL_SEEN).and_then(|seen| seen.parse().ok()).unwrap_or(0),
            session: label(LABEL_SESSION),
        };
        Some((label(LABEL_TERMINAL)?, hosted))
    }

    /// The dot to show. Plain shells and programs that report nothing have none.
    pub(super) fn activity(&self) -> Option<Activity> {
        let state = self.state.as_deref()?;
        Some(match state {
            "blocked" => Activity::NeedsInput,
            "working" => Activity::Working,
            _ if self.turn > self.seen_turn => Activity::DoneUnseen,
            _ => Activity::Idle,
        })
    }
}

impl AppView {
    /// Replace what is known with a fresh list from the core.
    pub(super) fn apply_hosted_snapshot(
        &mut self,
        terminals: Vec<HcTerminal>,
        cx: &mut Context<Self>,
    ) {
        self.hosted = terminals.iter().filter_map(Hosted::from_terminal).collect();
        self.hosted_addresses =
            self.hosted.iter().map(|(id, hosted)| (hosted.address.clone(), id.clone())).collect();
        cx.notify();
    }

    /// Apply one change the core announced.
    pub(super) fn apply_hosted_event(&mut self, event: HcEvent, cx: &mut Context<Self>) {
        let Some(address) = event.terminal else {
            return;
        };
        if event.kind == "created" {
            let record = serde_json::from_value::<HcTerminal>(event.data).ok();
            if let Some((id, hosted)) = record.as_ref().and_then(Hosted::from_terminal) {
                self.hosted_addresses.insert(address, id.clone());
                self.hosted.insert(id, hosted);
                cx.notify();
            }
            return;
        }
        let Some(id) = self.hosted_addresses.get(&address).cloned() else {
            return;
        };
        match event.kind.as_str() {
            "finished" | "removed" => {
                self.hosted.remove(&id);
                self.hosted_addresses.remove(&address);
            }
            "status" => {
                if let Some(hosted) = self.hosted.get_mut(&id) {
                    hosted.state = event.data["status"]["state"].as_str().map(str::to_owned);
                }
            }
            "turn" => {
                if let Some(hosted) = self.hosted.get_mut(&id) {
                    hosted.turn = event.data["turn"].as_u64().unwrap_or(hosted.turn);
                }
            }
            "labels" => {
                let session = event.data["labels"][LABEL_SESSION].as_str().map(str::to_owned);
                if let Some(hosted) = self.hosted.get_mut(&id) {
                    hosted.session = session.clone().or(hosted.session.take());
                }
                if let Some(session) = session {
                    self.remember_session(&id, &session, cx);
                }
            }
            _ => return,
        }
        cx.notify();
    }

    /// Store an agent's session id on its tab, so a later launch can resume
    /// the session even if the terminal itself is gone by then.
    fn remember_session(&mut self, terminal_id: &str, session: &str, cx: &mut Context<Self>) {
        let Some((path, pane_id, tab_id)) = self.locate_terminal(terminal_id) else {
            return;
        };
        let Some(tree) = self.trees.get(&path) else {
            return;
        };
        let already = tree.find_pane(&pane_id).is_some_and(|pane| {
            pane.tabs
                .iter()
                .any(|tab| tab.id == tab_id && tab.session_id.as_deref() == Some(session))
        });
        if already {
            return;
        }
        let tree = tree.updating_pane(&pane_id, &|pane| {
            let mut pane = pane.clone();
            if let Some(tab) = pane.tabs.iter_mut().find(|tab| tab.id == tab_id) {
                tab.session_id = Some(session.to_owned());
            }
            pane
        });
        self.trees.insert(path.clone(), tree);
        self.save_tree(&path, cx);
    }

    pub(super) fn tab_activity(&self, tab: &PaneTab) -> Option<Activity> {
        self.hosted.get(tab.terminal_id.as_ref()?)?.activity()
    }

    /// The most urgent activity among a workspace's agents.
    pub(super) fn workspace_activity(&self, workspace_path: &str) -> Option<Activity> {
        self.hosted
            .values()
            .filter(|hosted| hosted.workspace == workspace_path)
            .filter_map(Hosted::activity)
            .min()
    }

    /// The user is looking at these terminals: whatever they finished is
    /// now seen. Recorded as a label, so it holds across launches.
    pub(super) fn mark_seen(&mut self, visible: &[String]) {
        let Some(host) = self.host.clone() else {
            return;
        };
        let mut updates = Vec::new();
        for id in visible {
            if let Some(hosted) = self.hosted.get_mut(id)
                && hosted.turn > hosted.seen_turn
                && hosted.state.as_deref() != Some("working")
            {
                hosted.seen_turn = hosted.turn;
                updates.push((hosted.address.clone(), hosted.turn));
            }
        }
        if updates.is_empty() {
            return;
        }
        std::thread::spawn(move || {
            for (address, turn) in updates {
                let labels = BTreeMap::from([(LABEL_SEEN.to_owned(), turn.to_string())]);
                let _ = host.client().label(&address, &labels);
            }
        });
    }

    /// The program for a tab and the kind to label it with. `Err` carries a
    /// message for the user, such as an agent that is not installed.
    pub(super) fn command_for_tab(
        &self,
        tab: &PaneTab,
        workspace_path: &str,
    ) -> Result<(Vec<String>, &'static str), String> {
        match tab.kind {
            PaneTabKind::Shell => {
                let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
                Ok((vec![shell, "-l".into()], "shell"))
            }
            PaneTabKind::Claude => {
                let resolver = PathResolver::default();
                let launcher = AgentLauncher {
                    config: &self.config,
                    resolver: &resolver,
                    paths: &self.paths,
                    hook_binary: self.hook_binary.as_deref(),
                };
                let params = ClaudeParams {
                    workspace_path: workspace_path.to_owned(),
                    // A tab that had a session picks it up again.
                    resume: tab.resume || tab.session_id.is_some(),
                    session_id: tab.session_id.clone(),
                    ..Default::default()
                };
                let command = launcher.claude(&params).map_err(|error| error.to_string())?;
                Ok((command.command, "claude"))
            }
            other => Err(format!("{other:?} tabs are not available in this build yet.")),
        }
    }
}
