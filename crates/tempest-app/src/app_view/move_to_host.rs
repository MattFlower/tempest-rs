//! Moving a local Git worktree's work to an SSH host and carrying its agent on there.
//!
//! Coordinates preflight inspection, safe explicit-refspec Git pushing, host worktree
//! creation & HEAD verification, structured hand-off prompt generation, stopping the local
//! agent ONLY after the host agent starts, and keeping the local worktree marked as moved
//! with a one-click jump to the host folder.

use std::path::{Path, PathBuf};

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::{Disableable, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, SharedString, Window, div, px};
use tempest_core::config::home_dir;
use tempest_core::hosts::{self, HostRepo};
use tempest_core::move_to_host::{
    self, HandoffContext, HostMoveInspect, HostWorktreeSetup, LocalMoveInspect, LocalPushResult,
    MoveBlocker, MoveStepError, MovedWorktreeRecord, PushSummary, SharedRemote,
};
use tempest_core::pane::PaneTab;
use tempest_core::time::{iso8601, now_ms};
use tempest_core::types::{PaneTabKind, VcsType};
use tempest_core::worktree::{SourceRepo, Worktree};
use tempest_history::message::{MessageKind, ParsedMessage};

use super::core::AppCore;
use super::dialogs::{Dialog, DialogState};
use super::host_repos::HcRunner;
use super::{AppView, tree_without_tab};
use crate::theme;

/// In-flight handover waiting for the newly opened host agent tab to actually start
/// before stopping the local agent in the source worktree.
#[derive(Clone, Debug)]
pub(super) struct PendingMoveHandover {
    pub(super) local_worktree: String,
    pub(super) host_worktree: String,
    pub(super) machine: String,
    pub(super) branch: String,
    pub(super) local_agent_terminal_id: Option<String>,
    pub(super) agent_carry_description: String,
    pub(super) warnings: Vec<String>,
}

/// One candidate SSH host shown in the Move Worktree to Host dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HostCandidate {
    pub(super) machine: String,
    pub(super) connected: bool,
    pub(super) takes_work: bool,
    pub(super) linked_repo: Option<String>,
}

/// Agent detected in the local worktree to carry on to the host.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct MoveAgentOffer {
    pub(super) kind: Option<PaneTabKind>,
    pub(super) terminal_id: Option<String>,
    pub(super) last_user_request: Option<String>,
    pub(super) last_assistant_summary: Option<String>,
    pub(super) handoff_reason: String,
}

/// Full state of the Move Worktree to Host preflight / execution dialog.
pub(super) struct MoveToHostDialogState {
    pub(super) worktree: Worktree,
    pub(super) repo: SourceRepo,
    pub(super) candidates: Vec<HostCandidate>,
    pub(super) selected_machine: Option<String>,
    pub(super) preflight_gen: u64,
    pub(super) preflight_loading: bool,
    pub(super) local_inspect: Option<LocalMoveInspect>,
    pub(super) host_inspect: Option<HostMoveInspect>,
    pub(super) local_error: Option<String>,
    pub(super) host_error: Option<String>,
    pub(super) commit_wip: bool,
    pub(super) waiting_for_agent: bool,
    pub(super) agent_offer: MoveAgentOffer,
    pub(super) last_step_error: Option<MoveStepError>,
}

impl MoveToHostDialogState {
    pub(super) fn selected_candidate(&self) -> Option<&HostCandidate> {
        let machine = self.selected_machine.as_deref()?;
        self.candidates.iter().find(|c| c.machine == machine)
    }
}

fn agent_kind_str(kind: PaneTabKind) -> Option<&'static str> {
    match kind {
        PaneTabKind::Claude => Some("claude"),
        PaneTabKind::Codex => Some("codex"),
        PaneTabKind::Pi => Some("pi"),
        PaneTabKind::Antigravity => Some("antigravity"),
        _ => None,
    }
}

fn agent_display_name(kind: PaneTabKind) -> &'static str {
    match kind {
        PaneTabKind::Claude => "Claude",
        PaneTabKind::Codex => "Codex",
        PaneTabKind::Pi => "Pi",
        PaneTabKind::Antigravity => "Antigravity",
        _ => "Agent",
    }
}

fn kind_from_str(kind: &str) -> Option<PaneTabKind> {
    match kind {
        "claude" => Some(PaneTabKind::Claude),
        "codex" => Some(PaneTabKind::Codex),
        "pi" => Some(PaneTabKind::Pi),
        "antigravity" => Some(PaneTabKind::Antigravity),
        _ => None,
    }
}

fn last_part(path: &str) -> String {
    path.rsplit('/').find(|part| !part.is_empty()).unwrap_or("/").to_owned()
}

/// Extract the last non-empty user request and assistant reply from parsed messages.
fn last_user_and_assistant(messages: &[ParsedMessage]) -> (Option<String>, Option<String>) {
    let last_user = messages
        .iter()
        .rev()
        .find(|m| m.kind == MessageKind::User)
        .and_then(|m| m.text_content.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let last_assistant = messages
        .iter()
        .rev()
        .find(|m| m.kind == MessageKind::Assistant)
        .and_then(|m| m.text_content.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    (last_user, last_assistant)
}

/// Find a local Codex rollout file matching `session_id` under `~/.codex/sessions` (for reading
/// hand-off context ONLY — Codex rollouts are never copied to the host).
fn find_local_codex_rollout(codex_home: &Path, session_id: &str) -> Option<PathBuf> {
    if session_id.is_empty()
        || !session_id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return None;
    }
    let sessions = codex_home.join("sessions");
    fn walk(dir: &Path, depth: usize, suffix_plain: &str, suffix_zst: &str) -> Option<PathBuf> {
        if depth > 5 {
            return None;
        }
        let entries = std::fs::read_dir(dir).ok()?;
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                if let Some(found) = walk(&path, depth + 1, suffix_plain, suffix_zst) {
                    return Some(found);
                }
            } else if kind.is_file() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.ends_with(suffix_plain) || name.ends_with(suffix_zst) {
                    return Some(path);
                }
            }
        }
        None
    }
    let suffix_plain = format!("-{session_id}.jsonl");
    let suffix_zst = format!("-{session_id}.jsonl.zst");
    walk(&sessions, 0, &suffix_plain, &suffix_zst)
}

/// Inspect the local agent's transcript off the main thread to extract hand-off context
/// (last user request and last assistant summary) without copying any transcript to the host.
fn inspect_local_agent(
    kind: Option<PaneTabKind>,
    terminal_id: Option<String>,
    session_id: Option<String>,
    local_worktree: &str,
    home: PathBuf,
) -> MoveAgentOffer {
    let Some(kind) = kind else {
        return MoveAgentOffer {
            handoff_reason: "No agent is open in this worktree.".to_owned(),
            ..Default::default()
        };
    };
    let kind_name = agent_display_name(kind);
    if agent_kind_str(kind).is_none() {
        return MoveAgentOffer::default();
    }

    let mut last_user = None;
    let mut last_assistant = None;

    if let Some(sid) = session_id.as_deref().filter(|s| !s.is_empty()) {
        match kind {
            PaneTabKind::Claude => {
                let claude_dir = home.join(".claude");
                if let Some(path) =
                    move_to_host::find_local_claude_transcript(&claude_dir, local_worktree, sid)
                    && let Ok(msgs) = tempest_history::claude::parse_file(&path)
                {
                    (last_user, last_assistant) = last_user_and_assistant(&msgs);
                }
            }
            PaneTabKind::Pi => {
                let pi_sessions = home.join(".pi/agent/sessions");
                if let Some(path) =
                    move_to_host::validate_local_pi_transcript(&pi_sessions, Path::new(sid))
                    && let Ok(msgs) = tempest_history::pi::parse_file(&path)
                {
                    (last_user, last_assistant) = last_user_and_assistant(&msgs);
                }
            }
            PaneTabKind::Codex => {
                let codex_home = std::env::var_os("CODEX_HOME")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| home.join(".codex"));
                if let Some(path) = find_local_codex_rollout(&codex_home, sid)
                    && let Ok(msgs) = tempest_history::codex::parse_file(&path)
                {
                    (last_user, last_assistant) = last_user_and_assistant(&msgs);
                }
            }
            PaneTabKind::Antigravity => {
                let brain = home.join(".gemini/antigravity-cli/brain");
                let paths = tempest_history::antigravity::transcript_paths_for(sid, &brain);
                let chosen = paths
                    .truncated
                    .is_file()
                    .then_some(paths.truncated)
                    .or_else(|| paths.full.is_file().then_some(paths.full));
                if let Some(path) = chosen
                    && let Ok(msgs) = tempest_history::antigravity::parse_file(&path)
                {
                    (last_user, last_assistant) = last_user_and_assistant(&msgs);
                }
            }
            _ => {}
        }
    }

    let handoff_reason = format!(
        "Tempest will start a fresh {kind_name} on the host with a hand-off prompt (branch, recent commits, last request, and where things stand)."
    );

    MoveAgentOffer {
        kind: Some(kind),
        terminal_id,
        last_user_request: last_user,
        last_assistant_summary: last_assistant,
        handoff_reason,
    }
}

impl AppCore {
    /// Save `moved-worktrees.json` off the main thread.
    pub(super) fn save_moved_worktrees(&self, cx: &mut Context<Self>) {
        let store = self.moved_worktrees.clone();
        let paths = self.paths.clone();
        cx.background_executor()
            .spawn(async move {
                if let Err(error) = store.save(&paths) {
                    eprintln!("tempest: could not save moved-worktrees.json: {error}");
                }
            })
            .detach();
    }

    /// Called when the host agent terminal started for a move reports `TerminalViewEvent::Started`.
    /// Stops the local agent ONLY now that the host agent is confirmed running.
    pub(super) fn complete_pending_move_handover(
        &mut self,
        worktree_path: &str,
        terminal_id: &str,
        cx: &mut Context<Self>,
    ) {
        let matches = self
            .pending_move_handovers
            .get(terminal_id)
            .is_some_and(|p| p.host_worktree == worktree_path);
        if !matches {
            return;
        }
        let Some(handover) = self.pending_move_handovers.remove(terminal_id) else {
            return;
        };

        let mut stopped_local = false;
        if let Some(local_id) = handover.local_agent_terminal_id.as_deref() {
            if let Some((detached_win, pane_id, tab_id)) =
                self.locate_terminal_in_any(&handover.local_worktree, local_id)
            {
                self.update_tree_for(
                    detached_win.as_deref(),
                    &handover.local_worktree,
                    |tree| tree_without_tab(tree, &pane_id, &tab_id),
                    cx,
                );
                self.progress.remove(local_id);
                self.drop_closed_terminals(cx);
                stopped_local = true;
            } else if let Some(host) = self.host.clone() {
                let local_id = local_id.to_owned();
                let local_wt = handover.local_worktree.clone();
                std::thread::spawn(move || {
                    let _ = host.close_on(&local_id, None, Some(&local_wt));
                });
                stopped_local = true;
            }
        }

        let mut parts = vec![format!(
            "Moved '{}' to {}: {}.{}",
            handover.branch,
            handover.machine,
            handover.agent_carry_description,
            if stopped_local {
                " Stopped the local agent; your local worktree was kept."
            } else {
                ""
            }
        )];
        parts.extend(handover.warnings);
        self.show_notice(parts.join("\n"), cx);
        cx.notify();
    }

    /// Called if starting the host agent fails or its tab is closed before starting.
    /// Leaves the local agent running and reports what was and was not done.
    pub(super) fn fail_pending_move_handover(
        &mut self,
        worktree_path: &str,
        terminal_id: &str,
        reason: String,
        cx: &mut Context<Self>,
    ) {
        let matches = self
            .pending_move_handovers
            .get(terminal_id)
            .is_some_and(|p| p.host_worktree == worktree_path);
        if !matches {
            return;
        }
        let Some(handover) = self.pending_move_handovers.remove(terminal_id) else {
            return;
        };
        let mut msg = format!(
            "Branch '{}' was pushed and created on {}, but starting the host agent failed: {reason}. Your local worktree and local agent were left running.",
            handover.branch, handover.machine
        );
        if !handover.warnings.is_empty() {
            msg.push('\n');
            msg.push_str(&handover.warnings.join("\n"));
        }
        self.show_notice(msg, cx);
        cx.notify();
    }
}

struct MoveExecutionOutcome {
    machine: String,
    host_repo: String,
    host_origin: Option<String>,
    push: LocalPushResult,
    setup: HostWorktreeSetup,
    agent_kind: Option<PaneTabKind>,
    local_agent_terminal_id: Option<String>,
    handoff_prompt: Option<String>,
}

impl AppView {
    /// Entry point for the command palette (`worktree.move-to-host`).
    pub(super) fn open_move_selected_worktree_to_host(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selected) = self.selected.clone() else {
            self.notice = Some("Select a local Git worktree first.".to_owned());
            cx.notify();
            return;
        };
        if hosts::is_host_path(&selected) {
            self.notice = Some(
                "Moving a worktree from an SSH host is not supported yet (Mac → host only)."
                    .to_owned(),
            );
            cx.notify();
            return;
        }
        let worktree =
            self.core.read(cx).worktrees.values().flatten().find(|wt| wt.path == selected).cloned();
        let Some(worktree) = worktree else {
            self.notice = Some("Select a local Git worktree first.".to_owned());
            cx.notify();
            return;
        };
        self.open_move_worktree_to_host(worktree, window, cx);
    }

    /// Open the Move Worktree to Host preflight dialog for `worktree`.
    pub(super) fn open_move_worktree_to_host(
        &mut self,
        worktree: Worktree,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (repo, in_flight, candidates) = {
            let core = self.core.read(cx);
            let Some(repo) = core.repos.iter().find(|r| r.path == worktree.repo_path).cloned()
            else {
                self.notice = Some("Could not find this worktree's repository.".to_owned());
                cx.notify();
                return;
            };
            if repo.vcs_type != VcsType::Git {
                self.notice = Some(MoveBlocker::NotGitRepository.message());
                cx.notify();
                return;
            }
            let in_flight = core.moves_in_flight.contains(&worktree.path);
            let candidates = build_move_host_candidates(&repo.path, core);
            (repo, in_flight, candidates)
        };

        if in_flight {
            self.notice = Some(MoveBlocker::MoveAlreadyInFlight.message());
            cx.notify();
            return;
        }

        let selected_machine = candidates.first().map(|c| c.machine.clone());
        let state = MoveToHostDialogState {
            worktree,
            repo,
            candidates,
            selected_machine,
            preflight_gen: 0,
            preflight_loading: true,
            local_inspect: None,
            host_inspect: None,
            local_error: None,
            host_error: None,
            commit_wip: false,
            waiting_for_agent: false,
            agent_offer: MoveAgentOffer::default(),
            last_step_error: None,
        };
        self.open_dialog(Dialog::MoveToHost(Box::new(state)), window, cx);
        self.refresh_move_preflight(cx);
    }

    /// Whether the local worktree's context menu should show "Move Worktree to Host…".
    pub(super) fn can_show_move_to_host_menu(&self, worktree: &Worktree, cx: &App) -> bool {
        let core = self.core.read(cx);
        let is_git = core
            .repos
            .iter()
            .find(|r| r.path == worktree.repo_path)
            .is_some_and(|r| r.vcs_type == VcsType::Git);
        if !is_git {
            return false;
        }
        core.host_folders.repos_linked_to(&worktree.repo_path).next().is_some()
            || !core.machines.is_empty()
    }

    /// Return `Some((summary, needs_permission))` if any live agent in `worktree_path`
    /// is mid-turn (`working`) or waiting at a permission prompt (`blocked`).
    pub(super) fn busy_agent_in_worktree(
        &self,
        worktree_path: &str,
        cx: &App,
    ) -> Option<(String, bool)> {
        let core = self.core.read(cx);
        let mut working: Vec<&str> = Vec::new();
        let mut blocked: Vec<&str> = Vec::new();
        for hosted in core.hosted.values() {
            if hosted.worktree != worktree_path {
                continue;
            }
            if kind_from_str(&hosted.kind).is_none() {
                continue;
            }
            match hosted.state.as_deref() {
                Some("blocked") => blocked.push(hosted.kind.as_str()),
                Some("working") => working.push(hosted.kind.as_str()),
                _ => {}
            }
        }
        if !blocked.is_empty() {
            let label = blocked
                .first()
                .and_then(|k| kind_from_str(k))
                .map(agent_display_name)
                .unwrap_or("An agent");
            return Some((format!("{label} in this worktree"), true));
        }
        if !working.is_empty() {
            let label = working
                .first()
                .and_then(|k| kind_from_str(k))
                .map(agent_display_name)
                .unwrap_or("An agent");
            return Some((format!("{label} in this worktree"), false));
        }
        None
    }

    /// Choose the primary agent in `worktree_path` (if any) to carry on to the host.
    fn pick_local_agent(
        &self,
        worktree_path: &str,
        cx: &App,
    ) -> (Option<PaneTabKind>, Option<String>, Option<String>) {
        let core = self.core.read(cx);
        // 1. Collect all agent tabs across the primary tree and any detached window for this worktree.
        let mut tabs: Vec<PaneTab> = Vec::new();
        if let Some(tree) = core.trees.get(worktree_path) {
            for pane in tree.all_panes() {
                // Selected tab of each pane first.
                if let Some(sel) = pane.selected_tab()
                    && agent_kind_str(sel.kind).is_some()
                {
                    tabs.push(sel.clone());
                }
                for tab in &pane.tabs {
                    if agent_kind_str(tab.kind).is_some() && !tabs.iter().any(|t| t.id == tab.id) {
                        tabs.push(tab.clone());
                    }
                }
            }
        }
        for win in &core.windows {
            if win.detached
                && win.worktree.as_deref() == Some(worktree_path)
                && let Some(tree) = &win.detached_tree
            {
                for pane in tree.all_panes() {
                    for tab in &pane.tabs {
                        if agent_kind_str(tab.kind).is_some()
                            && !tabs.iter().any(|t| t.id == tab.id)
                        {
                            tabs.push(tab.clone());
                        }
                    }
                }
            }
        }
        // Prefer a tab whose terminal is currently live in `core.hosted`.
        let chosen = tabs
            .iter()
            .find(|t| t.terminal_id.as_deref().is_some_and(|id| core.hosted.contains_key(id)))
            .or_else(|| tabs.first());
        if let Some(tab) = chosen {
            let term_id = tab.terminal_id.clone();
            let session_id = term_id
                .as_deref()
                .and_then(|id| core.hosted.get(id))
                .and_then(|h| h.session.clone())
                .or_else(|| tab.session_id.clone());
            return (Some(tab.kind), term_id, session_id);
        }
        // Fallback: any live hosted agent in this worktree even without an open tab.
        if let Some((term_id, hosted)) = core
            .hosted
            .iter()
            .find(|(_, h)| h.worktree == worktree_path && kind_from_str(&h.kind).is_some())
        {
            return (kind_from_str(&hosted.kind), Some(term_id.clone()), hosted.session.clone());
        }
        (None, None, None)
    }

    /// Called when `AppCore` notifies; if the Move dialog is waiting for a busy agent
    /// to finish and no agent in the worktree is busy anymore, refresh preflight automatically.
    pub(super) fn sync_move_dialog_wait(&mut self, cx: &mut Context<Self>) {
        let waiting_path = match &self.dialog {
            Some(DialogState { busy: false, dialog: Dialog::MoveToHost(state), .. })
                if state.waiting_for_agent =>
            {
                Some(state.worktree.path.clone())
            }
            _ => None,
        };
        let Some(path) = waiting_path else {
            return;
        };
        if self.busy_agent_in_worktree(&path, cx).is_none() {
            if let Some(DialogState { busy: false, dialog: Dialog::MoveToHost(state), .. }) =
                &mut self.dialog
            {
                state.waiting_for_agent = false;
            }
            self.refresh_move_preflight(cx);
        }
    }

    /// Re-run preflight inspection off the main thread for the currently selected host.
    pub(super) fn refresh_move_preflight(&mut self, cx: &mut Context<Self>) {
        let (dialog_id, generation, worktree, repo, candidate, host_client) = {
            let Some(DialogState { id, dialog: Dialog::MoveToHost(state), error, .. }) =
                &mut self.dialog
            else {
                return;
            };
            state.preflight_gen = state.preflight_gen.wrapping_add(1);
            state.preflight_loading = true;
            state.local_error = None;
            state.host_error = None;
            state.host_inspect = None;
            *error = None;
            let wt = state.worktree.clone();
            let repo = state.repo.clone();
            let selected = state.selected_machine.clone();
            let generation = state.preflight_gen;
            let dialog_id = *id;

            // Refresh candidate connectivity/linked state from live AppCore.
            let core = self.core.read(cx);
            state.candidates = build_move_host_candidates(&repo.path, core);
            if selected.as_deref().is_none_or(|m| !state.candidates.iter().any(|c| c.machine == m))
            {
                state.selected_machine = state.candidates.first().map(|c| c.machine.clone());
            }
            let cand = state.selected_candidate().cloned();
            let host_client = core.host.clone();
            (dialog_id, generation, wt, repo, cand, host_client)
        };
        let agent_pick = self.pick_local_agent(&worktree.path, cx);
        cx.notify();

        let (agent_kind, agent_term_id, agent_session_id) = agent_pick;
        #[cfg(test)]
        let local_home = self.core.read(cx).home_override.clone().unwrap_or_else(home_dir);
        #[cfg(not(test))]
        let local_home = home_dir();
        cx.spawn(async move |this, cx| {
            let (local_res, host_res, agent_offer) = cx
                .background_executor()
                .spawn(async move {
                    let local_res = move_to_host::inspect_local(
                        Path::new(&worktree.path),
                        Path::new(&repo.path),
                    );
                    let agent_offer = inspect_local_agent(
                        agent_kind,
                        agent_term_id,
                        agent_session_id,
                        &worktree.path,
                        local_home,
                    );
                    let host_res = match (&local_res, &candidate, &host_client) {
                        (Ok(local), Some(cand), Some(host))
                            if cand.connected && cand.linked_repo.is_some() =>
                        {
                            let host_repo = cand.linked_repo.as_deref().unwrap_or_default();
                            let runner =
                                HcRunner { host: host.clone(), machine: cand.machine.clone() };
                            Some(move_to_host::inspect_host(
                                &runner,
                                host_repo,
                                Path::new(&worktree.path),
                                &worktree.name,
                                local,
                            ))
                        }
                        _ => None,
                    };
                    (local_res, host_res, agent_offer)
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                let Some(DialogState { id, dialog: Dialog::MoveToHost(state), .. }) =
                    &mut this.dialog
                else {
                    return;
                };
                if *id != dialog_id || state.preflight_gen != generation {
                    return;
                }
                state.preflight_loading = false;
                state.agent_offer = agent_offer;
                match local_res {
                    Ok(local) => {
                        if local.dirty_files.is_empty() {
                            state.commit_wip = false;
                        }
                        state.local_inspect = Some(local);
                        state.local_error = None;
                    }
                    Err(err) => {
                        state.local_inspect = None;
                        state.local_error = Some(err);
                    }
                }
                match host_res {
                    Some(Ok(host)) => {
                        state.host_inspect = Some(host);
                        state.host_error = None;
                    }
                    Some(Err(err)) => {
                        state.host_inspect = None;
                        state.host_error = Some(err);
                    }
                    None => {
                        state.host_inspect = None;
                        state.host_error = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn select_move_host(&mut self, machine: String, cx: &mut Context<Self>) {
        let changed = match &mut self.dialog {
            Some(DialogState { busy: false, dialog: Dialog::MoveToHost(state), .. })
                if state.selected_machine.as_deref() != Some(machine.as_str()) =>
            {
                state.selected_machine = Some(machine);
                state.last_step_error = None;
                true
            }
            _ => false,
        };
        if changed {
            self.refresh_move_preflight(cx);
        }
    }

    /// Compute the live blockers for the Move dialog right now.
    pub(super) fn move_dialog_blockers(
        &self,
        state: &MoveToHostDialogState,
        cx: &App,
    ) -> Vec<MoveBlocker> {
        let core = self.core.read(cx);
        let in_flight = core.moves_in_flight.contains(&state.worktree.path);
        let busy_agent = self.busy_agent_in_worktree(&state.worktree.path, cx);
        let Some(cand) = state.selected_candidate() else {
            return vec![MoveBlocker::RepoNotLinked { machine: "any SSH host".to_owned() }];
        };
        let connected = core.machines.iter().any(|m| m.name == cand.machine && m.is_connected());
        let linked = cand.linked_repo.is_some();
        let Some(local) = state.local_inspect.as_ref() else {
            return Vec::new();
        };
        move_to_host::evaluate_blockers(move_to_host::PreflightCheck {
            machine: &cand.machine,
            host_connected: connected,
            host_repo_linked: linked,
            in_flight,
            local,
            host: state.host_inspect.as_ref(),
            commit_wip: state.commit_wip,
            busy_agent,
        })
    }

    /// Whether the Move confirm button should currently be disabled.
    pub(super) fn move_dialog_disabled(&self, state: &MoveToHostDialogState, cx: &App) -> bool {
        if state.preflight_loading
            || state.local_error.is_some()
            || state.host_error.is_some()
            || state.local_inspect.is_none()
            || state.host_inspect.is_none()
        {
            return true;
        }
        !self.move_dialog_blockers(state, cx).is_empty()
    }

    /// Execute the move off the main thread: push branch -> create & verify host worktree ->
    /// build hand-off prompt -> open host worktree & start host agent -> stop local agent
    /// ONLY once host agent starts.
    pub(super) fn submit_move_to_host(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (
            dialog_id,
            worktree,
            repo,
            machine,
            host_repo,
            host_origin,
            branch,
            shared_remote,
            worktree_name,
            commit_wip,
            agent_offer,
            recent_commits,
            prepare_script,
            host_client,
        ) = {
            let Some(DialogState { id, busy, dialog: Dialog::MoveToHost(state), .. }) =
                &self.dialog
            else {
                return;
            };
            if *busy || state.preflight_loading {
                return;
            }
            if let Some(err) = state.local_error.clone().or_else(|| state.host_error.clone()) {
                return self.fail_dialog(err, cx);
            }
            let blockers = self.move_dialog_blockers(state, cx);
            if let Some(first) = blockers.first() {
                return self.fail_dialog(first.message(), cx);
            }
            let Some(cand) = state.selected_candidate().cloned() else {
                return self.fail_dialog("Choose an SSH host first.", cx);
            };
            let Some(host_repo) = cand.linked_repo.clone() else {
                return self.fail_dialog(
                    MoveBlocker::RepoNotLinked { machine: cand.machine }.message(),
                    cx,
                );
            };
            let Some(local) = state.local_inspect.clone() else {
                return self.fail_dialog("Local preflight has not completed yet.", cx);
            };
            let Some(branch) = local.branch.clone() else {
                return self.fail_dialog(MoveBlocker::DetachedHead.message(), cx);
            };
            let Some(host_inspect) = state.host_inspect.clone() else {
                return self.fail_dialog("Host preflight has not completed yet.", cx);
            };
            let Some(shared_remote) = host_inspect.shared_remote.clone() else {
                return self.fail_dialog(
                    MoveBlocker::NoSharedRemote { branch, machine: cand.machine }.message(),
                    cx,
                );
            };
            let Some(host_client) = self.core.read(cx).host.clone() else {
                return self.fail_dialog("herdr-core is not running.", cx);
            };
            let prepare_script = self
                .core
                .read(cx)
                .manager
                .as_ref()
                .map(|m| m.lock().repo_settings(&state.repo.path).prepare_script)
                .unwrap_or_default();
            (
                *id,
                state.worktree.clone(),
                state.repo.clone(),
                cand.machine,
                host_repo,
                host_inspect.repo_origin,
                branch,
                shared_remote,
                host_inspect.worktree_name,
                state.commit_wip,
                state.agent_offer.clone(),
                local.recent_commits,
                prepare_script,
                host_client,
            )
        };

        // Process-wide concurrency guard: prevents a second window on the same worktree
        // from ever starting a doubled move.
        let acquired =
            self.core.update(cx, |core, _| core.moves_in_flight.insert(worktree.path.clone()));
        if !acquired {
            return self.fail_dialog(MoveBlocker::MoveAlreadyInFlight.message(), cx);
        }

        if let Some(DialogState { busy, error, dialog: Dialog::MoveToHost(state), .. }) =
            &mut self.dialog
        {
            *busy = true;
            *error = None;
            state.last_step_error = None;
        }
        cx.notify();

        let core_handle = self.core.clone();
        let local_wt_guard = worktree.path.clone();

        cx.spawn_in(window, async move |this, cx| {
            let result: Result<MoveExecutionOutcome, Box<MoveStepError>> = cx
                .background_executor()
                .spawn(async move {
                    // Step 2: Explicit-refspec, non-force local push (with optional WIP commit).
                    let push = move_to_host::prepare_and_push_local(
                        Path::new(&worktree.path),
                        Path::new(&repo.path),
                        &branch,
                        &shared_remote.local_name,
                        shared_remote.remote_default_branch.as_deref(),
                        &machine,
                        commit_wip,
                    )?;

                    // Step 3: Create (or cleanly reuse) the host worktree & verify HEAD == pushed commit.
                    let runner = HcRunner { host: host_client, machine: machine.clone() };
                    let setup = move_to_host::setup_host_worktree(
                        &runner,
                        &host_repo,
                        &shared_remote.host_name,
                        &worktree_name,
                        &push,
                        Some(&prepare_script),
                    )?;

                    // Step 4: Build structured hand-off prompt if an agent was open locally.
                    let handoff_prompt = agent_offer.kind.map(|kind| {
                        let ctx = HandoffContext {
                            repo_name: repo.name.clone(),
                            machine: machine.clone(),
                            branch: push.branch.clone(),
                            commit: push.commit.clone(),
                            remote: push.remote.clone(),
                            created_wip_commit: push.created_wip_commit,
                            previous_agent_kind: Some(agent_display_name(kind).to_owned()),
                            last_user_request: agent_offer.last_user_request.clone(),
                            last_assistant_summary: agent_offer.last_assistant_summary.clone(),
                            recent_commits,
                        };
                        move_to_host::build_handoff_prompt(&ctx)
                    });

                    Ok(MoveExecutionOutcome {
                        machine,
                        host_repo,
                        host_origin,
                        push,
                        setup,
                        agent_kind: agent_offer.kind,
                        local_agent_terminal_id: agent_offer.terminal_id,
                        handoff_prompt,
                    })
                })
                .await;

            // Always release the process-wide in-flight lock on AppCore even if the dialog
            // or window was closed while the move was running.
            core_handle.update(cx, |core, cx| {
                core.moves_in_flight.remove(&local_wt_guard);
                cx.notify();
            });

            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(outcome) => {
                    this.finish_move_to_host(dialog_id, &local_wt_guard, outcome, window, cx)
                }
                Err(step_err) => {
                    let message = step_err.describe();
                    if let Some(DialogState {
                        id,
                        busy,
                        error,
                        dialog: Dialog::MoveToHost(state),
                        ..
                    }) = &mut this.dialog
                        && *id == dialog_id
                    {
                        *busy = false;
                        *error = Some(message);
                        state.last_step_error = Some(*step_err);
                        cx.notify();
                    } else {
                        this.notice = Some(message);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn finish_move_to_host(
        &mut self,
        dialog_id: u64,
        local_worktree_path: &str,
        outcome: MoveExecutionOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let local_repo = self
            .core
            .read(cx)
            .worktrees
            .values()
            .flatten()
            .find(|w| w.path == local_worktree_path)
            .map(|w| w.repo_path.clone());

        let kept = HostRepo {
            machine: outcome.machine.clone(),
            path: outcome.host_repo.clone(),
            name: last_part(&outcome.host_repo),
            local_repo,
            origin: outcome.host_origin.clone(),
            managed: false,
        };
        let agent_carry_tag = if outcome.agent_kind.is_some() {
            Some("handoff".to_owned())
        } else {
            Some("none".to_owned())
        };
        let record = MovedWorktreeRecord {
            local_path: local_worktree_path.to_owned(),
            machine: outcome.machine.clone(),
            host_path: outcome.setup.host_worktree_path.clone(),
            branch: outcome.push.branch.clone(),
            commit: outcome.push.commit.clone(),
            remote: outcome.push.remote.clone(),
            moved_at: iso8601(now_ms()),
            agent_carry: agent_carry_tag,
        };

        self.core.update(cx, |core, cx| {
            core.host_folders.add_repo(kept);
            core.moved_worktrees.set(record);
            core.save_moved_worktrees(cx);
        });
        self.apply_listed_worktrees(
            &outcome.machine,
            &outcome.host_repo,
            &outcome.setup.listed,
            window,
            cx,
        );
        self.host_folders_changed(cx);

        if matches!(&self.dialog, Some(DialogState { id, .. }) if *id == dialog_id) {
            self.close_dialog(window, cx);
        }
        // Close any stale MoveToHost dialog for the same worktree open in another window.
        let other_windows: Vec<_> = self
            .core
            .read(cx)
            .windows
            .iter()
            .filter(|w| w.id != self.window_id)
            .map(|w| (w.handle, w.view.clone()))
            .collect();
        let moved_local = local_worktree_path.to_owned();
        let moved_machine = outcome.machine.clone();
        if !other_windows.is_empty() {
            cx.defer(move |cx| {
                for (handle, view) in other_windows {
                    let _ = handle.update(cx, |_, win, cx| {
                        let _ = view.update(cx, |other, cx| {
                            let same = matches!(
                                &other.dialog,
                                Some(DialogState { dialog: Dialog::MoveToHost(s), .. })
                                if s.worktree.path == moved_local
                            );
                            if same {
                                other.close_dialog(win, cx);
                                other.notice = Some(format!(
                                    "This worktree was moved to {moved_machine} in another window."
                                ));
                                cx.notify();
                            }
                        });
                    });
                }
            });
        }

        let Some(host_wt_path) =
            hosts::host_path(&outcome.machine, &outcome.setup.host_worktree_path)
        else {
            return;
        };

        let mut warnings = outcome.setup.warnings.clone();
        if let Some(prep_err) = outcome.setup.prepare_error.clone() {
            warnings.push(prep_err);
        }

        if let Some(kind) = outcome.agent_kind {
            let host_term_id = uuid::Uuid::new_v4().to_string();
            let mut tab = PaneTab::new(kind, agent_display_name(kind));
            tab.terminal_id = Some(host_term_id.clone());
            tab.resume = false;
            tab.session_id = None;
            let carry_description =
                format!("started a fresh {} with a hand-off prompt", agent_display_name(kind));
            let handoff_prompt = outcome.handoff_prompt.clone();
            let handover = PendingMoveHandover {
                local_worktree: local_worktree_path.to_owned(),
                host_worktree: host_wt_path.clone(),
                machine: outcome.machine.clone(),
                branch: outcome.push.branch.clone(),
                local_agent_terminal_id: outcome.local_agent_terminal_id.clone(),
                agent_carry_description: carry_description.clone(),
                warnings: warnings.clone(),
            };

            self.core.update(cx, |core, _| {
                if let Some(prompt) = handoff_prompt {
                    core.first_prompts.insert((host_wt_path.clone(), host_term_id.clone()), prompt);
                }
                core.pending_move_handovers.insert(host_term_id.clone(), handover);
                let tree = core.trees.get(&host_wt_path).cloned().unwrap_or_else(|| {
                    tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(
                        tab.clone(),
                    )))
                });
                let updated =
                    if tree.all_panes().iter().any(|p| p.tabs.iter().any(|t| t.id == tab.id)) {
                        tree
                    } else {
                        let pane_id = tree.all_panes()[0].id.clone();
                        tree.updating_pane(&pane_id, &|pane| {
                            let mut pane = pane.clone();
                            pane.selected_tab_id = Some(tab.id.clone());
                            pane.tabs.push(tab.clone());
                            pane
                        })
                    };
                core.trees.insert(host_wt_path.clone(), updated);
            });
            self.select_worktree(&host_wt_path, window, cx);
            self.notice = Some(format!(
                "Moved '{}' to {}. Starting {} on {} ({carry_description})…",
                outcome.push.branch,
                outcome.machine,
                agent_display_name(kind),
                outcome.machine
            ));
        } else {
            self.select_worktree(&host_wt_path, window, cx);
            let short_sha = &outcome.push.commit[..outcome.push.commit.len().min(8)];
            let mut parts = vec![format!(
                "Moved '{}' ({short_sha}) to {}. Your local worktree was kept and marked as moved.",
                outcome.push.branch, outcome.machine
            )];
            parts.extend(warnings);
            self.notice = Some(parts.join("\n"));
        }
        cx.notify();
    }

    /// Cleanly abandon a host worktree created during a half-finished / failed move.
    pub(super) fn abandon_failed_move_host_worktree(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (dialog_id, machine, host_repo, host_wt_path, host_client) = {
            let Some(DialogState { id, busy: false, dialog: Dialog::MoveToHost(state), .. }) =
                &self.dialog
            else {
                return;
            };
            let Some(host_wt_path) =
                state.last_step_error.as_ref().and_then(|e| e.created_host_worktree.clone())
            else {
                return;
            };
            let Some(cand) = state.selected_candidate().cloned() else {
                return;
            };
            let Some(host_repo) = cand.linked_repo.clone() else {
                return;
            };
            let Some(host_client) = self.core.read(cx).host.clone() else {
                return;
            };
            (*id, cand.machine, host_repo, host_wt_path, host_client)
        };

        if let Some(DialogState { busy, error, .. }) = &mut self.dialog {
            *busy = true;
            *error = None;
        }
        cx.notify();

        cx.spawn_in(window, async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let runner = HcRunner { host: host_client, machine };
                    move_to_host::abandon_host_worktree(&runner, &host_repo, &host_wt_path)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match outcome {
                Ok(()) => {
                    if matches!(&this.dialog, Some(DialogState { id, .. }) if *id == dialog_id) {
                        this.close_dialog(window, cx);
                    }
                    this.notice = Some(
                        "Removed the incomplete host worktree. Any pushed branch remains on the remote; your local worktree is untouched."
                            .to_owned(),
                    );
                    cx.notify();
                }
                Err(err) => {
                    if let Some(DialogState { id, busy, error, .. }) = &mut this.dialog
                        && *id == dialog_id
                    {
                        *busy = false;
                        *error = Some(format!("Could not remove host worktree: {err}"));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Jump from a local worktree marked as moved to its host folder.
    pub(super) fn jump_to_moved_host_worktree(
        &mut self,
        local_path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let record = self.core.read(cx).moved_worktrees.get(local_path).cloned();
        let Some(record) = record else {
            return;
        };
        let Some(host_wt) = record.host_worktree_path() else {
            return;
        };
        let exists = self.core.read(cx).host_folders.find(&host_wt).is_some();
        if !exists {
            self.notice = Some(format!(
                "Host folder {} on {} is no longer in the sidebar.",
                record.host_path, record.machine
            ));
            cx.notify();
            return;
        }
        self.select_worktree(&host_wt, window, cx);
    }

    /// Clear the "moved to host" marker on a local worktree.
    pub(super) fn clear_moved_worktree_mark(&mut self, local_path: &str, cx: &mut Context<Self>) {
        self.core.update(cx, |core, cx| {
            if core.moved_worktrees.remove(local_path) {
                core.save_moved_worktrees(cx);
                cx.notify();
            }
        });
    }

    /// Render the Move Worktree to Host preflight dialog body.
    pub(super) fn render_move_to_host_dialog(
        &self,
        state: &MoveToHostDialogState,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> (SharedString, AnyElement, &'static str) {
        let mut body = div().flex().flex_col().gap_2p5();

        // 1. Target host selector.
        let mut host_chips = div().flex().flex_wrap().items_center().gap_1p5();
        if state.candidates.is_empty() {
            host_chips = host_chips.child(
                div()
                    .text_size(px(12.))
                    .text_color(theme::red())
                    .child("No SSH hosts are configured. Add one in Settings → SSH Hosts first."),
            );
        } else {
            for cand in &state.candidates {
                let selected = state.selected_machine.as_deref() == Some(cand.machine.as_str());
                let machine = cand.machine.clone();
                let id = format!("move-host-{}", cand.machine);
                let sel_id = id.clone();
                let mut label = cand.machine.clone();
                if !cand.connected {
                    label.push_str(" (offline)");
                } else if cand.linked_repo.is_none() {
                    label.push_str(" (not linked)");
                }
                let btn = Button::new(SharedString::from(id))
                    .debug_selector(move || sel_id.clone())
                    .xsmall()
                    .disabled(busy)
                    .label(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_move_host(machine.clone(), cx);
                    }));
                host_chips = host_chips.child(if selected { btn.primary() } else { btn.outline() });
            }
        }
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().text_size(px(11.)).text_color(theme::subtext()).child("Target host"))
                .child(host_chips),
        );

        // 2. Preflight summary (branch, push target, host path).
        if state.preflight_loading {
            body = body.child(
                div()
                    .text_size(px(12.))
                    .text_color(theme::overlay())
                    .child("Checking branch, remote, and host status…"),
            );
        } else if let Some(err) = &state.local_error {
            body = body.child(div().text_size(px(12.)).text_color(theme::red()).child(err.clone()));
        } else if let Some(local) = &state.local_inspect {
            let branch_label = local.branch.as_deref().unwrap_or("(detached HEAD)");
            let sha_label =
                local.head_commit.as_deref().map(|s| &s[..s.len().min(8)]).unwrap_or("none");
            let mut summary = div()
                .p_2p5()
                .rounded_md()
                .bg(theme::mantle())
                .border_1()
                .border_color(theme::surface1())
                .flex()
                .flex_col()
                .gap_1()
                .text_size(px(12.))
                .child(format!("Branch: {branch_label} ({sha_label})"));

            if let Some(host_err) = &state.host_error {
                summary = summary.child(
                    div().text_color(theme::red()).child(format!("Host check failed: {host_err}")),
                );
            } else if let Some(host) = &state.host_inspect {
                if let Some(shared) = &host.shared_remote {
                    let push_desc = describe_push(
                        shared,
                        branch_label,
                        host.push_summary.as_ref(),
                        state.commit_wip && !local.dirty_files.is_empty(),
                    );
                    summary = summary.child(push_desc);
                }
                let dest_line = if let Some(existing) = &host.existing_worktree {
                    format!(
                        "Host worktree: {} (existing checkout on '{}' — will verify HEAD)",
                        existing.path, existing.branch
                    )
                } else {
                    format!("Host worktree: {}", host.dest_path)
                };
                summary = summary.child(div().text_color(theme::subtext1()).child(dest_line));
            }
            body = body.child(summary);

            // 3. Uncommitted changes & explicit WIP commit opt-in.
            if !local.dirty_files.is_empty() {
                let count = local.dirty_files.len();
                let mut files_box = div()
                    .p_2()
                    .rounded_md()
                    .bg(theme::mantle())
                    .border_1()
                    .border_color(theme::surface1())
                    .flex()
                    .flex_col()
                    .gap_1();
                for file in local.dirty_files.iter().take(10) {
                    files_box = files_box.child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::subtext1())
                            .child(format!("{} {}", file.status, file.path)),
                    );
                }
                if count > 10 {
                    files_box = files_box.child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child(format!("… and {} more", count - 10)),
                    );
                }
                let checked = state.commit_wip;
                body = body.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1p5()
                        .child(files_box)
                        .child(
                            Checkbox::new("move-commit-wip")
                                .debug_selector(|| "move-commit-wip".to_owned())
                                .checked(checked)
                                .disabled(busy)
                                .label(format!(
                                    "Commit all {count} uncommitted {} as a work-in-progress commit on '{}' and push it",
                                    if count == 1 { "change" } else { "changes" },
                                    branch_label
                                ))
                                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                    if let Some(DialogState {
                                        busy: false,
                                        dialog: Dialog::MoveToHost(state),
                                        error,
                                        ..
                                    }) = &mut this.dialog
                                    {
                                        state.commit_wip = *checked;
                                        *error = None;
                                        cx.notify();
                                    }
                                })),
                        ),
                );
            }

            // 4. Agent carry-on section (fresh agent on host with structured hand-off prompt).
            let agent_box = div()
                .p_2p5()
                .rounded_md()
                .bg(theme::mantle())
                .border_1()
                .border_color(theme::surface1())
                .flex()
                .flex_col()
                .gap_1p5()
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(theme::subtext())
                        .child("Agent carry-on"),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::subtext1())
                        .child(state.agent_offer.handoff_reason.clone()),
                );
            body = body.child(agent_box);

            // 5. Blockers & Wait-for-agent button.
            let blockers = self.move_dialog_blockers(state, cx);
            let has_busy_agent =
                blockers.iter().any(|b| matches!(b, MoveBlocker::AgentBusy { .. }));
            if !blockers.is_empty() {
                let mut blocker_box = div()
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(theme::red().opacity(0.4))
                    .bg(theme::red().opacity(0.08))
                    .flex()
                    .flex_col()
                    .gap_1();
                for b in &blockers {
                    blocker_box = blocker_box.child(
                        div().text_size(px(12.)).text_color(theme::red()).child(b.message()),
                    );
                }
                if has_busy_agent {
                    let waiting = state.waiting_for_agent;
                    blocker_box = blocker_box.child(
                        div().pt_1().child(
                            Button::new("move-wait-for-agent")
                                .debug_selector(|| "move-wait-for-agent".to_owned())
                                .xsmall()
                                .outline()
                                .disabled(busy || waiting)
                                .label(if waiting {
                                    "Waiting for agent to finish…"
                                } else {
                                    "Wait for Agent to Finish"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(DialogState {
                                        busy: false,
                                        dialog: Dialog::MoveToHost(state),
                                        ..
                                    }) = &mut this.dialog
                                    {
                                        state.waiting_for_agent = true;
                                        cx.notify();
                                    }
                                })),
                        ),
                    );
                }
                body = body.child(blocker_box);
            }

            // 6. Plain disclosure of what will NOT come along.
            let mut not_moved = vec![
                "• Running terminals, shells, and dev servers are not moved.",
                "• Gitignored files (such as .env or local secrets) are not copied over SSH; only committed Git contents travel through the shared remote.",
                "• Your local worktree is kept on this Mac and marked as moved; its local agent stops only after the host agent starts.",
            ];
            if local.has_worktree_include {
                not_moved.push(
                    "• .worktreeinclude is not copied to SSH hosts (matches host worktree creation).",
                );
            }
            let mut disclose = div()
                .flex()
                .flex_col()
                .gap_0p5()
                .text_size(px(11.))
                .text_color(theme::overlay())
                .child(
                    div()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(theme::subtext())
                        .child("What will not come along"),
                );
            for line in not_moved {
                disclose = disclose.child(line);
            }
            body = body.child(disclose);
        }

        // 7. Recovery button if a previous attempt created a host worktree before failing.
        if let Some(step_err) = &state.last_step_error
            && step_err.created_host_worktree.is_some()
        {
            body = body.child(
                div().flex().items_center().gap_2().child(
                    Button::new("move-abandon-host-worktree")
                        .debug_selector(|| "move-abandon-host-worktree".to_owned())
                        .xsmall()
                        .danger()
                        .disabled(busy)
                        .label("Abandon Host Worktree")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.abandon_failed_move_host_worktree(window, cx);
                        })),
                ),
            );
        }

        let confirm = if state.last_step_error.is_some() { "Retry Move" } else { "Move to Host" };
        (
            format!("Move '{}' to Host", state.worktree.label()).into(),
            body.into_any_element(),
            confirm,
        )
    }
}

fn build_move_host_candidates(local_repo: &str, core: &AppCore) -> Vec<HostCandidate> {
    let mut machines: Vec<String> = Vec::new();
    for linked in core.host_folders.repos_linked_to(local_repo) {
        if !machines.contains(&linked.machine) {
            machines.push(linked.machine.clone());
        }
    }
    for known in &core.machines {
        if !machines.contains(&known.name) {
            machines.push(known.name.clone());
        }
    }
    let mut candidates: Vec<HostCandidate> = machines
        .into_iter()
        .map(|machine| {
            let connected = core.machines.iter().any(|m| m.name == machine && m.is_connected());
            let takes_work = core.host_folders.takes_work(&machine);
            let linked_repo = core
                .host_folders
                .repos_linked_to(local_repo)
                .find(|r| r.machine == machine)
                .map(|r| r.path.clone());
            HostCandidate { machine, connected, takes_work, linked_repo }
        })
        .collect();
    candidates
        .sort_by_key(|c| (c.linked_repo.is_none(), !c.connected, !c.takes_work, c.machine.clone()));
    candidates
}

fn describe_push(
    shared: &SharedRemote,
    branch: &str,
    summary: Option<&PushSummary>,
    adding_wip: bool,
) -> String {
    let base = match summary {
        Some(PushSummary::NewRemoteBranch) => {
            format!(
                "Push: new branch 'refs/heads/{branch}' → {} ({})",
                shared.local_name, shared.normalized
            )
        }
        Some(PushSummary::Ahead(n)) => format!(
            "Push: {n} {} on 'refs/heads/{branch}' → {} ({})",
            if *n == 1 { "commit" } else { "commits" },
            shared.local_name,
            shared.normalized
        ),
        Some(PushSummary::UpToDate) => format!(
            "Push: 'refs/heads/{branch}' is up to date on {} ({})",
            shared.local_name, shared.normalized
        ),
        Some(PushSummary::Diverged { ahead, behind }) => format!(
            "Push: 'refs/heads/{branch}' diverged ({ahead} ahead, {behind} behind) from {} — non-fast-forward push will be rejected (never force-pushed)",
            shared.local_name
        ),
        None => format!("Push: 'refs/heads/{branch}' → {}", shared.local_name),
    };
    if adding_wip { format!("{base} (+ 1 WIP commit)") } else { base }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;

    use gpui_kit::TestAppContext;
    use tempest_core::agents::claude_project_dir_name;
    use tempest_core::commands::get_command;
    use tempest_hc::{Machine, RunParams};
    use tempest_term::hosted::{LABEL_KIND, LABEL_TERMINAL, LABEL_WORKTREE, SessionHost};

    use super::super::AVAILABLE_COMMANDS;
    use super::super::agents::Hosted;
    use super::super::test_support::{add_second_worktree, app_on_repo, eventually, git};
    use crate::host_fs::test_support::ScratchHost;

    fn setup_shared_remote_and_host_repo(
        scratch: &super::super::test_support::Scratch,
        far_home: &Path,
        view: &gpui_kit::Entity<AppView>,
        host: &ScratchHost,
        cx: &mut gpui_kit::VisualTestContext,
    ) -> (PathBuf, String, SourceRepo) {
        // Add .gitignore for `.env` in the local repo and create bare remote.
        std::fs::write(scratch.repo.join(".gitignore"), ".env\n").unwrap();
        git(&scratch.repo, &["add", ".gitignore"]);
        git(&scratch.repo, &["commit", "-q", "-m", "ignore env"]);

        let bare = scratch.repo.parent().unwrap().join("remote.git");
        let shared_url = "git@example.test:team/app.git";
        git(&scratch.repo, &["clone", "-q", "--bare", ".", &bare.display().to_string()]);
        git(&scratch.repo, &["remote", "add", "origin", shared_url]);
        git(&scratch.repo, &["config", &format!("url.{}/.insteadOf", bare.display()), shared_url]);
        git(&scratch.repo, &["fetch", "-q", "origin"]);
        git(
            &scratch.repo,
            &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"],
        );

        std::fs::write(
            far_home.join(".gitconfig"),
            format!("[url \"{}/\"]\n\tinsteadOf = {shared_url}\n", bare.display()),
        )
        .unwrap();
        let host_repo = far_home.join("tempest/repos/app");
        std::fs::create_dir_all(host_repo.parent().unwrap()).unwrap();
        let out = std::process::Command::new("git")
            .args(["clone", "-q", shared_url, &host_repo.display().to_string()])
            .env("HOME", far_home)
            .env("GIT_CONFIG_GLOBAL", far_home.join(".gitconfig"))
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "host clone failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let host_repo_str = host_repo.canonicalize().unwrap().to_string_lossy().into_owned();

        let machines = host.client.machines().unwrap();
        let repo = view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, _| {
                core.host = Some(SessionHost::from_client(host.client.clone()));
                core.machines = machines;
                let repo = core.repos[0].clone();
                core.host_folders.add_repo(HostRepo {
                    machine: host.machine.clone(),
                    path: host_repo_str.clone(),
                    name: "app".to_owned(),
                    local_repo: Some(repo.path.clone()),
                    origin: Some(shared_url.to_owned()),
                    managed: true,
                });
                repo
            })
        });
        (bare, host_repo_str, repo)
    }

    fn install_stub_claude(far_home: &Path) -> PathBuf {
        let bin = far_home.join("stub-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let log_file = far_home.join("claude-args.txt");
        let stub = bin.join("claude");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nsleep 30\n",
                tempest_core::agents::shell_quote(&log_file.to_string_lossy())
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let line = format!("export PATH=\"{}:$PATH\"\n", bin.display());
        for rc in [".profile", ".zprofile", ".bash_profile", ".zshrc", ".bashrc"] {
            std::fs::write(far_home.join(rc), &line).unwrap();
        }
        log_file
    }

    #[gpui_kit::test]
    fn move_to_host_command_registered_and_refused_on_host_folder(cx: &mut TestAppContext) {
        assert!(get_command("worktree.move-to-host").is_some());
        assert!(AVAILABLE_COMMANDS.contains(&"worktree.move-to-host"));

        let (_scratch, view, cx) = app_on_repo(cx);
        let host_wt = view.update_in(cx, |app, window, cx| {
            let wt =
                app.core.update(cx, |core, _| core.host_folders.add("box", "/srv/app").unwrap());
            app.select_worktree(&wt, window, cx);
            app.run_command("worktree.move-to-host", window, cx);
            wt
        });
        view.read_with(cx, |app, _| {
            assert_eq!(app.selected.as_deref(), Some(host_wt.as_str()));
            assert!(app.dialog.is_none());
            assert!(app.notice.is_some());
        });
    }

    #[gpui_kit::test]
    fn move_to_host_second_window_prevents_doubled_move(cx: &mut TestAppContext) {
        let (scratch, view1, cx) = app_on_repo(cx);
        let feat_path = add_second_worktree(&scratch, "feat-win", &view1, cx);
        let core = view1.read_with(cx, |app, _| app.core.clone());

        // Open a second window sharing the same process-wide AppCore.
        view1.update_in(cx, |app, window, cx| app.run_command("window.new", window, cx));
        eventually(cx, "two windows open", |cx| core.read_with(cx, |c, _| c.windows.len() == 2));
        let (handle2, view2) = core.read_with(cx, |c, _| {
            let w = &c.windows[1];
            (w.handle, w.view.upgrade().unwrap())
        });

        let worktree = core.read_with(cx, |c, _| {
            c.worktrees.values().flatten().find(|w| w.path == feat_path).cloned().unwrap()
        });

        // Simulate Window 1 having a move already in flight for `feat_path`.
        core.update(cx, |c, cx| {
            c.moves_in_flight.insert(feat_path.clone());
            cx.notify();
        });

        // Window 2 trying to open Move Worktree to Host for the same worktree is refused.
        let _ = cx.update_window(handle2, |_, window, cx| {
            view2
                .update(cx, |app, cx| app.open_move_worktree_to_host(worktree.clone(), window, cx));
        });
        view2.read_with(cx, |app, _| {
            assert!(app.dialog.is_none());
            assert!(
                app.notice.as_deref().is_some_and(|n| n.contains("already being moved")),
                "{:?}",
                app.notice
            );
        });

        // Clear lock, open dialog in Window 2, then acquire lock in Window 1 before Window 2 submits.
        core.update(cx, |c, cx| {
            c.moves_in_flight.clear();
            c.machines.push(Machine {
                id: "m1".into(),
                name: "box".into(),
                target: "box".into(),
                state: "connected".into(),
                ..Default::default()
            });
            cx.notify();
        });
        let _ = cx.update_window(handle2, |_, window, cx| {
            view2
                .update(cx, |app, cx| app.open_move_worktree_to_host(worktree.clone(), window, cx));
        });
        eventually(cx, "preflight finished in window 2", |cx| {
            view2.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) if !s.preflight_loading)
            })
        });
        core.update(cx, |c, cx| {
            c.moves_in_flight.insert(feat_path.clone());
            cx.notify();
        });
        let _ = cx.update_window(handle2, |_, window, cx| {
            view2.update(cx, |app, cx| {
                let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &app.dialog else {
                    panic!("expected move dialog");
                };
                assert!(app.move_dialog_disabled(s, cx));
                app.submit_move_to_host(window, cx);
            });
        });
        view2.read_with(cx, |app, _| {
            let err = app.dialog.as_ref().and_then(|d| d.error.as_deref()).unwrap_or("");
            assert!(err.contains("already being moved"), "{err}");
        });
    }

    #[gpui_kit::test]
    fn move_to_host_preflight_refuses_default_branch_dirty_and_busy_agent_with_wait(
        cx: &mut TestAppContext,
    ) {
        let Some(host) = ScratchHost::start_with_isolated_home("move-pre") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let far_home = host.far_home.as_ref().unwrap().path().canonicalize().unwrap();
        let (scratch, view, cx) = app_on_repo(cx);
        let (_bare, _host_repo, _repo) =
            setup_shared_remote_and_host_repo(&scratch, &far_home, &view, &host, cx);

        // 1. Default branch (`main`) is refused.
        let default_wt = view.read_with(cx, |app, cx| {
            app.core
                .read(cx)
                .worktrees
                .values()
                .flatten()
                .find(|w| w.path == scratch.worktree)
                .cloned()
                .unwrap()
        });
        view.update_in(cx, |app, window, cx| {
            app.open_move_worktree_to_host(default_wt, window, cx);
        });
        eventually(cx, "default branch preflight finished", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) if !s.preflight_loading)
            })
        });
        view.read_with(cx, |app, cx| {
            let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &app.dialog else {
                panic!("expected MoveToHost dialog");
            };
            let blockers = app.move_dialog_blockers(s, cx);
            assert!(
                blockers.iter().any(
                    |b| matches!(b, MoveBlocker::DefaultBranch { branch } if branch == "main")
                ),
                "{blockers:?}"
            );
            assert!(app.move_dialog_disabled(s, cx));
        });

        // 2. Feature branch with dirty file + gitignored `.env` + busy/permission-waiting agent.
        let feat_path = add_second_worktree(&scratch, "feat-check", &view, cx);
        std::fs::write(Path::new(&feat_path).join("draft.txt"), "wip\n").unwrap();
        std::fs::write(Path::new(&feat_path).join(".env"), "SECRET=1\n").unwrap();
        let feat_wt = view.read_with(cx, |app, cx| {
            app.core
                .read(cx)
                .worktrees
                .values()
                .flatten()
                .find(|w| w.path == feat_path)
                .cloned()
                .unwrap()
        });

        // Mark a Claude agent in `feat-check` as mid-turn (`working`).
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.hosted.insert(
                    "agent-1".into(),
                    Hosted {
                        address: "t1".into(),
                        worktree: feat_path.clone(),
                        kind: "claude".into(),
                        pid: None,
                        state: Some("working".into()),
                        labelled_at: 0,
                        turn: 1,
                        seen_turn: 1,
                        session: None,
                        instance: None,
                        created_ms: 1,
                    },
                );
            });
            app.open_move_worktree_to_host(feat_wt, window, cx);
        });
        eventually(cx, "feature preflight finished", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) if !s.preflight_loading)
            })
        });
        view.read_with(cx, |app, cx| {
            let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &app.dialog else {
                panic!("expected MoveToHost dialog");
            };
            let local = s.local_inspect.as_ref().unwrap();
            assert_eq!(local.dirty_files.len(), 1);
            assert_eq!(local.dirty_files[0].path, "draft.txt");

            let blockers = app.move_dialog_blockers(s, cx);
            assert!(blockers.iter().any(|b| matches!(b, MoveBlocker::DirtyWorktree { count: 1 })));
            assert!(
                blockers
                    .iter()
                    .any(|b| matches!(b, MoveBlocker::AgentBusy { needs_permission: false, .. }))
            );
            assert!(app.move_dialog_disabled(s, cx));
        });

        // Opt into WIP commit -> dirty blocker clears, busy agent blocker remains.
        view.update_in(cx, |app, _, _| {
            if let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &mut app.dialog {
                s.commit_wip = true;
            }
        });
        view.read_with(cx, |app, cx| {
            let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &app.dialog else {
                panic!("expected MoveToHost dialog");
            };
            let blockers = app.move_dialog_blockers(s, cx);
            assert!(!blockers.iter().any(|b| matches!(b, MoveBlocker::DirtyWorktree { .. })));
            assert!(blockers.iter().any(|b| matches!(b, MoveBlocker::AgentBusy { .. })));
        });

        // Switch agent state to permission prompt (`blocked`) and click Wait.
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, _| {
                core.hosted.get_mut("agent-1").unwrap().state = Some("blocked".into());
            });
        });
        view.read_with(cx, |app, cx| {
            let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &app.dialog else {
                panic!("expected MoveToHost dialog");
            };
            let blockers = app.move_dialog_blockers(s, cx);
            assert!(
                blockers
                    .iter()
                    .any(|b| matches!(b, MoveBlocker::AgentBusy { needs_permission: true, .. }))
            );
        });
        view.update_in(cx, |app, _, _| {
            if let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &mut app.dialog {
                s.waiting_for_agent = true;
            }
        });

        // Agent finishes turn (`idle`) -> waiting_for_agent clears and preflight refreshes cleanly!
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                core.hosted.get_mut("agent-1").unwrap().state = Some("idle".into());
                cx.notify();
            });
        });
        eventually(cx, "waiting clears once agent is idle", |cx| {
            view.read_with(cx, |app, cx| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::MoveToHost(s), .. })
                    if !s.waiting_for_agent && !s.preflight_loading && app.move_dialog_blockers(s, cx).is_empty())
            })
        });
    }

    #[gpui_kit::test]
    fn move_to_host_e2e_wip_handoff_and_local_agent_stopped_after_start(cx: &mut TestAppContext) {
        let Some(host) = ScratchHost::start_with_isolated_home("move-e2e") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let far_home = host.far_home.as_ref().unwrap().path().canonicalize().unwrap();
        let stub_log = install_stub_claude(&far_home);
        let (scratch, view, cx) = app_on_repo(cx);
        let (bare, _host_repo, repo) =
            setup_shared_remote_and_host_repo(&scratch, &far_home, &view, &host, cx);

        // Configure a prepare script on the local repo to verify it runs on the host worktree.
        view.update_in(cx, |app, _, cx| {
            let mgr = app.core.read(cx).manager.clone().unwrap();
            let mut m = mgr.lock();
            let mut settings = m.repo_settings(&repo.path);
            settings.prepare_script = "echo prepared > .host-prepared".to_owned();
            m.save_repo_settings(&repo.path, &settings).unwrap();
        });

        // Isolated local fake HOME for local transcript testing (never touches ~/.claude).
        let fake_local_home = tempfile::tempdir().unwrap();
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, _| {
                core.home_override = Some(fake_local_home.path().to_path_buf());
            });
        });

        // --- Part A: WIP commit + Hand-off prompt + local agent stopped ONLY after host starts ---
        let feat_a = add_second_worktree(&scratch, "feat-handoff", &view, cx);
        std::fs::write(Path::new(&feat_a).join("change.txt"), "hello host\n").unwrap();
        std::fs::write(Path::new(&feat_a).join(".env"), "SECRET=stay-on-mac\n").unwrap();

        // Start a real harmless local terminal in the scratch core labelled as a Claude agent.
        let local_agent_id = uuid::Uuid::new_v4().to_string();
        let mut local_labels = BTreeMap::from([
            ("tempest".to_owned(), "1".to_owned()),
            (LABEL_TERMINAL.to_owned(), local_agent_id.clone()),
            (LABEL_WORKTREE.to_owned(), feat_a.clone()),
            (LABEL_KIND.to_owned(), "claude".to_owned()),
        ]);
        let sid_a = "11111111-2222-4333-8444-555555555555";
        local_labels.insert("tempest.session".to_owned(), sid_a.to_owned());
        let local_started = host
            .client
            .run(RunParams {
                on: None,
                argv: vec!["/bin/sleep".into(), "30".into()],
                cwd: Some(feat_a.clone()),
                env: BTreeMap::new(),
                labels: local_labels,
                cols: 80,
                rows: 24,
            })
            .unwrap();
        // Write a local Claude transcript so we test both last-prompt extraction and opt-in default=false.
        let claude_proj =
            fake_local_home.path().join(".claude/projects").join(claude_project_dir_name(&feat_a));
        std::fs::create_dir_all(&claude_proj).unwrap();
        let tx_a = claude_proj.join(format!("{sid_a}.jsonl"));
        std::fs::write(
            &tx_a,
            format!(
                "{{\"type\":\"user\",\"cwd\":\"{feat_a}\",\"sessionId\":\"{sid_a}\",\"message\":{{\"role\":\"user\",\"content\":\"Implement retry backoff\"}}}}\n\
                 {{\"type\":\"assistant\",\"cwd\":\"{feat_a}\",\"sessionId\":\"{sid_a}\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"Drafted initial retry helper\"}}]}}}}\n"
            ),
        )
        .unwrap();

        let wt_a = view.update_in(cx, |app, window, cx| {
            let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
            tab.terminal_id = Some(local_agent_id.clone());
            tab.session_id = Some(sid_a.to_owned());
            let wt = app.core.update(cx, |core, _| {
                core.hosted.insert(
                    local_agent_id.clone(),
                    Hosted {
                        address: local_started.address.clone(),
                        worktree: feat_a.clone(),
                        kind: "claude".into(),
                        pid: None,
                        state: Some("idle".into()),
                        labelled_at: 0,
                        turn: 1,
                        seen_turn: 1,
                        session: Some(sid_a.to_owned()),
                        instance: None,
                        created_ms: 1,
                    },
                );
                core.trees.insert(
                    feat_a.clone(),
                    tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(tab))),
                );
                core.worktrees.values().flatten().find(|w| w.path == feat_a).cloned().unwrap()
            });
            app.open_move_worktree_to_host(wt.clone(), window, cx);
            wt
        });

        eventually(cx, "preflight A finished", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) if !s.preflight_loading)
            })
        });

        // Opt into commit_wip and submit.
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &mut app.dialog else {
                panic!("expected MoveToHost dialog");
            };
            s.commit_wip = true;
            app.submit_move_to_host(window, cx);
        });

        let expected_host_wt_a = format!(
            "ssh://{}{}/tempest/worktrees/repos-app/wt-feat-handoff",
            host.machine,
            far_home.display()
        );
        eventually(cx, "worktree A moved to host and stub claude launched", |cx| {
            view.read_with(cx, |app, cx| {
                if let Some(DialogState { error: Some(err), .. }) = &app.dialog {
                    panic!("dialog error during move A: {err}");
                }
                let core = app.core.read(cx);
                if !core.tab_errors.is_empty() {
                    panic!("tab_errors during move A: {:?}", core.tab_errors);
                }
                app.selected.as_deref() == Some(expected_host_wt_a.as_str())
                    && core.pending_move_handovers.is_empty()
                    && stub_log.exists()
            })
        });

        // Verify host worktree contents, prepare script, HEAD, no .env, and hand-off prompt!
        let host_dir_a = far_home.join("tempest/worktrees/repos-app/wt-feat-handoff");
        assert_eq!(std::fs::read_to_string(host_dir_a.join("change.txt")).unwrap(), "hello host\n");
        assert!(host_dir_a.join(".host-prepared").exists());
        assert!(!host_dir_a.join(".env").exists(), "ignored .env must not be copied");
        // Verify transcript was NOT copied when opt-in was unchecked.
        assert!(!far_home.join(".claude").exists());
        // Verify stub claude received the hand-off prompt containing the last user request.
        let args_a = std::fs::read_to_string(&stub_log).unwrap();
        assert!(args_a.contains("Implement retry backoff"), "{args_a}");
        assert!(args_a.contains("feat-handoff"), "{args_a}");
        assert!(!args_a.contains("--resume"), "{args_a}");
        // Verify local worktree is kept on disk and marked as moved!
        assert!(Path::new(&feat_a).join("change.txt").exists());
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let rec = core.moved_worktrees.get(&feat_a).expect("local worktree marked as moved");
            assert_eq!(rec.machine, host.machine);
            assert_eq!(rec.agent_carry.as_deref(), Some("handoff"));
            let notice = core.notice.as_deref().unwrap_or("");
            assert!(notice.contains("hand-off prompt"), "{notice}");
            assert!(notice.contains("Stopped the local agent"), "{notice}");
        });
        // Verify local agent terminal was stopped in herdr-core once host started!
        eventually(cx, "local agent stopped in hc", |_| {
            host.client
                .list(&BTreeMap::from([(LABEL_TERMINAL.to_owned(), local_agent_id.clone())]))
                .map(|list| list.is_empty())
                .unwrap_or(false)
        });
        // Verify jumping from local worktree navigates back to the host worktree.
        view.update_in(cx, |app, window, cx| {
            app.select_worktree(&feat_a, window, cx);
            assert_eq!(app.selected.as_deref(), Some(feat_a.as_str()));
            app.jump_to_moved_host_worktree(&feat_a, window, cx);
            assert_eq!(app.selected.as_deref(), Some(expected_host_wt_a.as_str()));
        });
        let _ = wt_a;

        // --- Part B: Host agent launch failure leaves local agent intact ---
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
                tab.terminal_id = Some("local-keep-alive".into());
                core.trees.insert(
                    feat_a.clone(),
                    tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(tab))),
                );
                core.pending_move_handovers.insert(
                    "host-failed-term".into(),
                    PendingMoveHandover {
                        local_worktree: feat_a.clone(),
                        host_worktree: expected_host_wt_a.clone(),
                        machine: host.machine.clone(),
                        branch: "feat-handoff".into(),
                        local_agent_terminal_id: Some("local-keep-alive".into()),
                        agent_carry_description: "handoff".into(),
                        warnings: Vec::new(),
                    },
                );
                core.fail_pending_move_handover(
                    &expected_host_wt_a,
                    "host-failed-term",
                    "host disconnected".into(),
                    cx,
                );
                // Local agent tab MUST still exist!
                assert!(core.locate_terminal_in_any(&feat_a, "local-keep-alive").is_some());
                assert!(core.notice.as_deref().is_some_and(|n| n.contains("left running")));
            });
        });

        // Confirm bare remote's `main` was never touched by any move.
        let main_log = std::process::Command::new("git")
            .args(["log", "-n", "1", "--format=%s", "refs/heads/main"])
            .current_dir(&bare)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&main_log.stdout).trim(), "ignore env");
    }

    #[gpui_kit::test]
    fn move_to_host_handles_push_rejected_and_host_unreachable_mid_move(cx: &mut TestAppContext) {
        let Some(host) = ScratchHost::start_with_isolated_home("move-err") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let far_home = host.far_home.as_ref().unwrap().path().canonicalize().unwrap();
        let (scratch, view, cx) = app_on_repo(cx);
        let (bare, _host_repo, _repo) =
            setup_shared_remote_and_host_repo(&scratch, &far_home, &view, &host, cx);

        // 1. Push rejected (non-fast-forward on remote): local worktree untouched, lock released.
        let feat_rej = add_second_worktree(&scratch, "feat-rej", &view, cx);
        std::fs::write(Path::new(&feat_rej).join("a.txt"), "local\n").unwrap();
        git(Path::new(&feat_rej), &["add", "a.txt"]);
        git(Path::new(&feat_rej), &["commit", "-q", "-m", "local commit"]);
        // Advance `feat-rej` on bare remote from a separate clone so push is non-fast-forward.
        let other = scratch.repo.parent().unwrap().join("other-clone");
        git(
            scratch.repo.parent().unwrap(),
            &["clone", "-q", &bare.display().to_string(), &other.display().to_string()],
        );
        git(&other, &["checkout", "-q", "-b", "feat-rej"]);
        std::fs::write(other.join("b.txt"), "remote\n").unwrap();
        git(&other, &["add", "b.txt"]);
        git(&other, &["commit", "-q", "-m", "remote commit"]);
        git(&other, &["push", "-q", "origin", "feat-rej:feat-rej"]);

        let wt_rej = view.read_with(cx, |app, cx| {
            app.core
                .read(cx)
                .worktrees
                .values()
                .flatten()
                .find(|w| w.path == feat_rej)
                .cloned()
                .unwrap()
        });
        view.update_in(cx, |app, window, cx| app.open_move_worktree_to_host(wt_rej, window, cx));
        eventually(cx, "preflight rej finished", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) if !s.preflight_loading)
            })
        });
        view.update_in(cx, |app, window, cx| app.submit_move_to_host(window, cx));
        eventually(cx, "push rejected surfaces in dialog", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { busy: false, error: Some(_), .. }))
            })
        });
        view.read_with(cx, |app, cx| {
            let err = app.dialog.as_ref().unwrap().error.as_deref().unwrap();
            assert!(err.contains("Git push"), "{err}");
            assert!(app.core.read(cx).moves_in_flight.is_empty());
            assert!(app.core.read(cx).moved_worktrees.get(&feat_rej).is_none());
        });

        // 2. Host unreachable mid-move (after preflight passes, drop machine from hc before submit).
        let feat_drop = add_second_worktree(&scratch, "feat-drop", &view, cx);
        std::fs::write(Path::new(&feat_drop).join("d.txt"), "drop\n").unwrap();
        git(Path::new(&feat_drop), &["add", "d.txt"]);
        git(Path::new(&feat_drop), &["commit", "-q", "-m", "drop commit"]);
        let wt_drop = view.read_with(cx, |app, cx| {
            app.core
                .read(cx)
                .worktrees
                .values()
                .flatten()
                .find(|w| w.path == feat_drop)
                .cloned()
                .unwrap()
        });
        view.update_in(cx, |app, window, cx| app.open_move_worktree_to_host(wt_drop, window, cx));
        eventually(cx, "preflight drop finished", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) if !s.preflight_loading)
            })
        });
        // Drop the host machine in herdr-core right before clicking Move.
        host.client.remove_machine(&host.machine).unwrap();
        view.update_in(cx, |app, window, cx| app.submit_move_to_host(window, cx));
        eventually(cx, "host unreachable mid-move reported", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { busy: false, error: Some(_), .. }))
            })
        });
        view.read_with(cx, |app, cx| {
            let err = app.dialog.as_ref().unwrap().error.as_deref().unwrap();
            assert!(err.contains("remains on the remote"), "{err}");
            assert!(err.contains("left untouched"), "{err}");
            assert!(app.core.read(cx).moves_in_flight.is_empty());
        });
    }
}
