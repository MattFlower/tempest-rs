//! Moving a local Git worktree's work to an SSH host and carrying its agent on there.
//!
//! Coordinates preflight inspection, host-target identity/link binding, safe explicit-refspec
//! Git pushing bound to reviewed WIP snapshots, host worktree creation & post-prepare HEAD
//! verification, structured hand-off prompt generation, stopping the local agent ONLY after
//! positive host-agent readiness (or explicit confirmation on hookless hosts) and re-checking
//! that the local agent stayed idle, and keeping the local worktree marked as moved with a
//! one-click jump to the host folder.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::{Disableable, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, SharedString, Window, div, px};
use tempest_core::config::home_dir;
use tempest_core::host_helpers::HostHelpersStatus;
use tempest_core::host_worktrees::{HostRunner, RunOutput};
use tempest_core::hosts;
use tempest_core::move_to_host::{
    self, HandoffContext, HostMoveInspect, HostWorktreeSetup, LocalMoveInspect, LocalPushParams,
    LocalPushResult, MoveBlocker, MoveStepError, MovedWorktreeRecord, PushSummary, SharedRemote,
};
use tempest_core::pane::PaneTab;
use tempest_core::time::{iso8601, now_ms};
use tempest_core::types::{PaneTabKind, VcsType};
use tempest_core::worktree::{SourceRepo, Worktree};
use tempest_history::message::{MessageKind, ParsedMessage};
use tempest_term::hosted::SessionHost;

use super::core::AppCore;
use super::dialogs::{Dialog, DialogState};
use super::hosts::HostHelperUiState;
use super::{AppView, tree_without_tab};
use crate::{host_fs, theme};

/// Grace period for hookless host launches before transitioning to manual local-agent
/// confirmation (long enough for an immediate `/bin/sh` exit 127 to fire `Exited`).
const HOOKLESS_SETTLE_GRACE: Duration = Duration::from_millis(600);

/// Pinned SSH host identity and repository link captured at preflight/selection time,
/// verified before host mutations, result application, prompt handover, and abandonment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HostTargetBinding {
    pub(super) machine: String,
    pub(super) machine_id: String,
    pub(super) target: String,
    pub(super) host_repo: String,
    pub(super) launch_epoch: u64,
}

/// `HostRunner` pinned to a verified [`HostTargetBinding`] and atomic `host_launch_epoch`.
struct BoundHcRunner {
    host: SessionHost,
    binding: HostTargetBinding,
    epoch_atom: Arc<AtomicU64>,
}

impl BoundHcRunner {
    fn verify_live(&self) -> Result<(), String> {
        if self.epoch_atom.load(Ordering::SeqCst) != self.binding.launch_epoch {
            return Err(format!(
                "Host '{}' configuration or registration changed during the move; aborted before running on the host.",
                self.binding.machine
            ));
        }
        let machines = self
            .host
            .client()
            .machines()
            .map_err(|error| host_fs::hc_error(&self.binding.machine, error))?;
        let matches = machines.iter().any(|m| {
            m.name == self.binding.machine
                && m.id == self.binding.machine_id
                && m.target == self.binding.target
                && m.is_connected()
        });
        if !matches {
            return Err(format!(
                "Host '{}' disconnected or was rebound to a different target during the move.",
                self.binding.machine
            ));
        }
        Ok(())
    }
}

impl HostRunner for BoundHcRunner {
    fn run(&self, argv: &[&str], cwd: Option<&str>, within: Duration) -> Result<RunOutput, String> {
        self.verify_live()?;
        let out = self
            .host
            .client()
            .exec_argv(
                Some(&self.binding.machine),
                argv,
                cwd,
                &host_fs::agent_env(&self.binding.machine),
                None,
                within,
            )
            .map_err(|error| host_fs::hc_error(&self.binding.machine, error))?;
        let stdout_lossy = std::str::from_utf8(&out.stdout).is_err();
        Ok(RunOutput {
            code: if out.timed_out { None } else { out.code },
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            truncated: out.truncated,
            stdout_lossy,
        })
    }
}

/// In-flight handover waiting for positive provider startup/readiness (or explicit confirmation
/// on hookless hosts) before stopping the local agent in the source worktree.
#[derive(Clone, Debug)]
pub(super) struct PendingMoveHandover {
    pub(super) local_worktree: String,
    pub(super) host_worktree: String,
    pub(super) machine: String,
    pub(super) branch: String,
    pub(super) agent_name: &'static str,
    pub(super) local_agent_terminal_id: Option<String>,
    pub(super) local_agent_session: Option<String>,
    pub(super) local_agent_turn: Option<u64>,
    pub(super) agent_carry_description: String,
    pub(super) warnings: Vec<String>,
    /// True when Tempest helpers are Ready on the target host so hook readiness is expected.
    pub(super) expect_hooks: bool,
    /// True once `TerminalViewEvent::Started` fired on the host terminal.
    pub(super) started: bool,
    /// True for hookless hosts after the initial startup grace window passes without exit;
    /// keeps the local agent running and exposes an explicit "Stop Local Agent" action.
    pub(super) awaiting_confirmation: bool,
}

/// One candidate SSH host shown in the Move Worktree to Host dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HostCandidate {
    pub(super) machine: String,
    pub(super) machine_id: String,
    pub(super) target: String,
    pub(super) connected: bool,
    pub(super) takes_work: bool,
    pub(super) linked_repo: Option<String>,
}

/// Agent detected in the local worktree to carry on to the host.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct MoveAgentOffer {
    pub(super) kind: Option<PaneTabKind>,
    pub(super) terminal_id: Option<String>,
    pub(super) session_id: Option<String>,
    pub(super) turn: Option<u64>,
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
    /// Pinned host identity & link captured when preflight ran for the selected host.
    pub(super) host_binding: Option<HostTargetBinding>,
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
    /// Pinned host binding from the failed attempt so Abandon verifies exact host identity.
    pub(super) failed_binding: Option<HostTargetBinding>,
    /// True when an earlier attempt created a host worktree whose prepare script did not finish.
    pub(super) retry_run_prepare: bool,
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
/// hand-off context ONLY — transcripts are never copied to the host).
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
    turn: Option<u64>,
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
        session_id,
        turn,
        last_user_request: last_user,
        last_assistant_summary: last_assistant,
        handoff_reason,
    }
}

struct MoveExecutionOutcome {
    binding: HostTargetBinding,
    push: LocalPushResult,
    setup: HostWorktreeSetup,
    agent_kind: Option<PaneTabKind>,
    local_agent_terminal_id: Option<String>,
    local_agent_session: Option<String>,
    local_agent_turn: Option<u64>,
    handoff_prompt: Option<String>,
}

impl AppCore {
    /// Save `moved-worktrees.json` off the main thread in strictly serialized monotonic order
    /// so an older background write can never overwrite a newer mark, clear, or rename.
    pub(super) fn save_moved_worktrees(&self, cx: &mut Context<Self>) {
        *self.moved_worktrees_latest.lock() = self.moved_worktrees.clone();
        let latest = self.moved_worktrees_latest.clone();
        let save_lock = self.moved_worktrees_save_lock.clone();
        let paths = self.paths.clone();
        cx.background_executor()
            .spawn(async move {
                let _guard = save_lock.lock().unwrap_or_else(|e| e.into_inner());
                let snapshot = latest.lock().clone();
                if let Err(error) = snapshot.save(&paths) {
                    eprintln!("tempest: could not save moved-worktrees.json: {error}");
                }
            })
            .detach();
    }

    /// Verify that a pinned host binding still matches the live machine registration, target,
    /// launch epoch, and repository link in `AppCore`.
    pub(super) fn verify_move_host_binding(
        &self,
        local_repo: &str,
        binding: &HostTargetBinding,
    ) -> Result<(), String> {
        let live_epoch = self.host_launch_epoch.get(&binding.machine).copied().unwrap_or(0);
        if live_epoch != binding.launch_epoch {
            return Err(format!(
                "Host '{}' settings or registration changed during the move; handover cancelled.",
                binding.machine
            ));
        }
        let live_machine = self.machines.iter().any(|m| {
            m.name == binding.machine
                && m.id == binding.machine_id
                && m.target == binding.target
                && m.is_connected()
        });
        if !live_machine {
            return Err(format!(
                "Host '{}' disconnected or was rebound to a different target during the move; handover cancelled.",
                binding.machine
            ));
        }
        let still_linked = self
            .host_folders
            .repos_linked_to(local_repo)
            .any(|r| r.machine == binding.machine && r.path == binding.host_repo);
        if !still_linked {
            return Err(format!(
                "Repository link to {} on '{}' was removed during the move; handover cancelled.",
                binding.host_repo, binding.machine
            ));
        }
        Ok(())
    }

    /// Check whether any live agent in `worktree_path` is mid-turn (`working`) or waiting at
    /// a permission prompt (`blocked`).
    pub(super) fn busy_agent_in_worktree(&self, worktree_path: &str) -> Option<(String, bool)> {
        let mut working: Vec<&str> = Vec::new();
        let mut blocked: Vec<&str> = Vec::new();
        for hosted in self.hosted.values() {
            if hosted.worktree != worktree_path || kind_from_str(&hosted.kind).is_none() {
                continue;
            }
            match hosted.state.as_deref() {
                Some("blocked") => blocked.push(hosted.kind.as_str()),
                Some("working") => working.push(hosted.kind.as_str()),
                _ => {}
            }
        }
        if let Some(first) = blocked.first() {
            let label = kind_from_str(first).map(agent_display_name).unwrap_or("An agent");
            return Some((format!("{label} in this worktree"), true));
        }
        if let Some(first) = working.first() {
            let label = kind_from_str(first).map(agent_display_name).unwrap_or("An agent");
            return Some((format!("{label} in this worktree"), false));
        }
        None
    }

    /// Complete the Git/worktree half of a move directly on `AppCore` so closing the initiating
    /// window mid-move never drops state persistence, link verification, or lock release.
    fn complete_move_execution(
        &mut self,
        local_worktree_path: &str,
        local_repo: &str,
        outcome: MoveExecutionOutcome,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        // Re-verify host identity, launch epoch, and repository link BEFORE applying results
        // or handing off any prompt containing local transcript excerpts.
        if let Err(reason) = self.verify_move_host_binding(local_repo, &outcome.binding) {
            self.moves_in_flight.remove(local_worktree_path);
            self.show_notice(
                format!("{reason} Your local worktree and local agent were left untouched."),
                cx,
            );
            cx.notify();
            return Err(reason);
        }

        let Some(host_wt_path) =
            hosts::host_path(&outcome.binding.machine, &outcome.setup.host_worktree_path)
        else {
            self.moves_in_flight.remove(local_worktree_path);
            return Err("Invalid host worktree path.".to_owned());
        };

        let agent_carry_tag = if outcome.agent_kind.is_some() {
            Some("handoff".to_owned())
        } else {
            Some("none".to_owned())
        };
        let record = MovedWorktreeRecord {
            local_path: local_worktree_path.to_owned(),
            machine: outcome.binding.machine.clone(),
            host_path: outcome.setup.host_worktree_path.clone(),
            branch: outcome.push.branch.clone(),
            commit: outcome.push.commit.clone(),
            remote: outcome.push.remote.clone(),
            moved_at: iso8601(now_ms()),
            agent_carry: agent_carry_tag,
        };

        // Reconcile listed worktrees against the EXISTING linked host repo without re-adding
        // a removed link, and persist both `host_folders` and `moved_worktrees`.
        let (_gone, changed) = self.host_folders.sync_worktrees(
            &outcome.binding.machine,
            &outcome.binding.host_repo,
            &outcome.setup.listed,
        );
        if changed {
            self.save_host_folders(cx);
        }
        self.moved_worktrees.set(record);
        self.save_moved_worktrees(cx);

        // Close any stale MoveToHost dialogs for this worktree across all open windows.
        let all_windows: Vec<_> = self.windows.iter().map(|w| (w.handle, w.view.clone())).collect();
        let moved_local = local_worktree_path.to_owned();
        let moved_machine = outcome.binding.machine.clone();
        if !all_windows.is_empty() {
            cx.defer(move |cx| {
                for (handle, view) in all_windows {
                    let _ = handle.update(cx, |_, win, cx| {
                        let _ = view.update(cx, |other, cx| {
                            let same = matches!(
                                &other.dialog,
                                Some(DialogState { dialog: Dialog::MoveToHost(s), .. })
                                if s.worktree.path == moved_local
                            );
                            if same {
                                other.close_dialog(win, cx);
                                other.notice =
                                    Some(format!("This worktree was moved to {moved_machine}."));
                                cx.notify();
                            }
                        });
                    });
                }
            });
        }

        let warnings = outcome.setup.warnings.clone();
        if let Some(kind) = outcome.agent_kind {
            // Hydrate any saved layout for a reused host worktree BEFORE appending our tab.
            self.ensure_worktree_tree(&host_wt_path, cx);

            let host_term_id = uuid::Uuid::new_v4().to_string();
            let agent_name = agent_display_name(kind);
            let mut tab = PaneTab::new(kind, agent_name);
            tab.terminal_id = Some(host_term_id.clone());
            tab.resume = false;
            tab.session_id = None;
            let carry_description = format!("started a fresh {agent_name} with a hand-off prompt");

            let expect_hooks = matches!(
                self.host_helpers.get(&outcome.binding.machine),
                Some(HostHelperUiState::Status(HostHelpersStatus::Ready { .. }))
            );

            let handover = PendingMoveHandover {
                local_worktree: local_worktree_path.to_owned(),
                host_worktree: host_wt_path.clone(),
                machine: outcome.binding.machine.clone(),
                branch: outcome.push.branch.clone(),
                agent_name,
                local_agent_terminal_id: outcome.local_agent_terminal_id.clone(),
                local_agent_session: outcome.local_agent_session.clone(),
                local_agent_turn: outcome.local_agent_turn,
                agent_carry_description: carry_description.clone(),
                warnings,
                expect_hooks,
                started: false,
                awaiting_confirmation: false,
            };

            if let Some(prompt) = outcome.handoff_prompt {
                self.first_prompts.insert((host_wt_path.clone(), host_term_id.clone()), prompt);
            }
            self.pending_move_handovers.insert(host_term_id, handover);

            let tree = self.trees.get(&host_wt_path).cloned().unwrap_or_else(|| {
                tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(tab.clone())))
            });
            let updated = if tree.all_panes().iter().any(|p| p.tabs.iter().any(|t| t.id == tab.id))
            {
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
            self.trees.insert(host_wt_path.clone(), updated);
            self.save_tree(&host_wt_path, cx);

            // Keep `moves_in_flight` reserved until host agent confirms readiness, exits,
            // fails to spawn, or settles in hookless confirmation mode.
            self.show_notice(
                format!(
                    "Moved '{}' to {}. Starting {agent_name} on {} ({carry_description})…",
                    outcome.push.branch, outcome.binding.machine, outcome.binding.machine
                ),
                cx,
            );
        } else {
            // No agent to hand over: release in-flight lock now.
            self.moves_in_flight.remove(local_worktree_path);
            let short_sha = &outcome.push.commit[..outcome.push.commit.len().min(8)];
            let mut parts = vec![format!(
                "Moved '{}' ({short_sha}) to {}. Your local worktree was kept and marked as moved.",
                outcome.push.branch, outcome.binding.machine
            )];
            parts.extend(warnings);
            self.show_notice(parts.join("\n"), cx);
        }

        cx.notify();
        Ok(host_wt_path)
    }

    /// Called when the host terminal PTY fires `TerminalViewEvent::Started`.
    /// Never stops the local agent on raw `/bin/sh` launch alone (e.g. a missing binary still
    /// exits 127 immediately after `Started`): waits for positive hook readiness when helpers
    /// are installed, or keeps the local agent running for explicit confirmation on hookless hosts.
    pub(super) fn on_pending_move_handover_started(
        &mut self,
        worktree_path: &str,
        terminal_id: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(handover) = self
            .pending_move_handovers
            .get_mut(terminal_id)
            .filter(|p| p.host_worktree == worktree_path)
        else {
            return;
        };
        handover.started = true;
        if handover.expect_hooks {
            // Keep `moves_in_flight` reserved and wait for `confirm_pending_move_handover_ready`
            // (or an exit / spawn failure).
            return;
        }
        // Hookless host: allow a short grace window so an immediate `/bin/sh` exit 127 is caught
        // as a startup failure, then keep the local agent running for explicit confirmation.
        let tid = terminal_id.to_owned();
        let wt = worktree_path.to_owned();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HOOKLESS_SETTLE_GRACE).await;
            let _ = this.update(cx, |core, cx| {
                let Some(handover) = core
                    .pending_move_handovers
                    .get_mut(&tid)
                    .filter(|p| p.host_worktree == wt && !p.expect_hooks && !p.awaiting_confirmation)
                else {
                    return;
                };
                handover.awaiting_confirmation = true;
                let local_wt = handover.local_worktree.clone();
                let branch = handover.branch.clone();
                let machine = handover.machine.clone();
                let agent_name = handover.agent_name;
                let has_local = handover.local_agent_terminal_id.is_some();
                let warnings = handover.warnings.clone();
                core.moves_in_flight.remove(&local_wt);

                let mut parts = vec![if has_local {
                    format!(
                        "Moved '{branch}' to {machine} and started {agent_name} (without Tempest helpers). Your local agent was kept running — click 'Stop Local Agent' in the local worktree toolbar once you see it ready."
                    )
                } else {
                    format!("Moved '{branch}' to {machine} and started {agent_name}.")
                }];
                parts.extend(warnings);
                core.show_notice(parts.join("\n"), cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Called when the host agent reports positive hook/session readiness (`state`, `turn`, or
    /// `session` via `tempest-hook` / OSC 7501). Stops the local agent ONLY after re-verifying
    /// its session identity and idle status, and releases `moves_in_flight`.
    pub(super) fn confirm_pending_move_handover_ready(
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
        self.moves_in_flight.remove(&handover.local_worktree);

        let local_outcome = self.stop_moved_local_agent_if_safe(&handover, cx);
        let mut parts = vec![format!(
            "Moved '{}' to {}: {}.{}",
            handover.branch, handover.machine, handover.agent_carry_description, local_outcome
        )];
        parts.extend(handover.warnings);
        self.show_notice(parts.join("\n"), cx);
        cx.notify();
    }

    /// Revalidate local agent identity and idle status right before stopping it so a turn or
    /// permission prompt started during the move is never killed.
    fn stop_moved_local_agent_if_safe(
        &mut self,
        handover: &PendingMoveHandover,
        cx: &mut Context<Self>,
    ) -> &'static str {
        let Some(local_id) = handover.local_agent_terminal_id.as_deref() else {
            return "";
        };

        // Re-check whether ANY agent in the local worktree became busy or waiting for permission.
        if self.busy_agent_in_worktree(&handover.local_worktree).is_some() {
            return " Your local agent became active during the move, so it was left running.";
        }

        // Re-verify the exact captured local agent's worktree, session identity, and turn counter.
        if let Some(hosted) = self.hosted.get(local_id) {
            let same_wt = hosted.worktree == handover.local_worktree;
            let same_session = handover
                .local_agent_session
                .as_deref()
                .is_none_or(|expected| hosted.session.as_deref() == Some(expected));
            let same_turn =
                handover.local_agent_turn.is_none_or(|expected| hosted.turn == expected);
            let idle = !matches!(hosted.state.as_deref(), Some("working" | "blocked"));
            if !same_wt || !same_session || !same_turn || !idle {
                return " Your local agent changed state during the move, so it was left running.";
            }
        }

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
            " Stopped the local agent; your local worktree was kept."
        } else if let Some(host) = self.host.clone() {
            let local_id = local_id.to_owned();
            let local_wt = handover.local_worktree.clone();
            std::thread::spawn(move || {
                let _ = host.close_on(&local_id, None, Some(&local_wt));
            });
            " Stopped the local agent; your local worktree was kept."
        } else {
            ""
        }
    }

    /// Called if the newly launched host agent terminal exits before positive readiness
    /// (for example `/bin/sh` exiting 127 when the agent CLI is not installed on the host).
    pub(super) fn on_pending_move_handover_exited(
        &mut self,
        worktree_path: &str,
        terminal_id: &str,
        code: Option<u32>,
        cx: &mut Context<Self>,
    ) {
        let matches = self
            .pending_move_handovers
            .get(terminal_id)
            .is_some_and(|p| p.host_worktree == worktree_path);
        if !matches {
            return;
        }
        let reason = match code {
            Some(c) => format!("host agent exited with status {c} before confirming startup"),
            None => "host agent terminated before confirming startup".to_owned(),
        };
        self.fail_pending_move_handover(worktree_path, terminal_id, reason, cx);
    }

    /// Called if starting the host agent fails, exits early, or its tab is closed before ready.
    /// Leaves the local agent running, releases `moves_in_flight`, and reports clearly.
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
        self.moves_in_flight.remove(&handover.local_worktree);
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
            host_binding: None,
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
            failed_binding: None,
            retry_run_prepare: false,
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

    /// Explicit user action to stop a local agent kept running after a hookless host launch.
    pub(super) fn confirm_stop_moved_local_agent(
        &mut self,
        local_worktree: &str,
        cx: &mut Context<Self>,
    ) {
        self.core.update(cx, |core, cx| {
            let key = core
                .pending_move_handovers
                .iter()
                .find(|(_, h)| h.local_worktree == local_worktree && h.awaiting_confirmation)
                .map(|(k, _)| k.clone());
            let Some(key) = key else {
                return;
            };
            let Some(handover) = core.pending_move_handovers.remove(&key) else {
                return;
            };
            let outcome = core.stop_moved_local_agent_if_safe(&handover, cx);
            let msg = if outcome.is_empty() {
                "Local agent was already closed.".to_owned()
            } else {
                outcome.trim().to_owned()
            };
            core.show_notice(msg, cx);
            cx.notify();
        });
    }

    /// Choose the primary agent in `worktree_path` (if any) to carry on to the host.
    fn pick_local_agent(
        &self,
        worktree_path: &str,
        cx: &App,
    ) -> (Option<PaneTabKind>, Option<String>, Option<String>, Option<u64>) {
        let core = self.core.read(cx);
        let mut tabs: Vec<PaneTab> = Vec::new();
        if let Some(tree) = core.trees.get(worktree_path) {
            for pane in tree.all_panes() {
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
        let chosen = tabs
            .iter()
            .find(|t| t.terminal_id.as_deref().is_some_and(|id| core.hosted.contains_key(id)))
            .or_else(|| tabs.first());
        if let Some(tab) = chosen {
            let term_id = tab.terminal_id.clone();
            let hosted = term_id.as_deref().and_then(|id| core.hosted.get(id));
            let session_id =
                hosted.and_then(|h| h.session.clone()).or_else(|| tab.session_id.clone());
            let turn = hosted.map(|h| h.turn);
            return (Some(tab.kind), term_id, session_id, turn);
        }
        if let Some((term_id, hosted)) = core
            .hosted
            .iter()
            .find(|(_, h)| h.worktree == worktree_path && kind_from_str(&h.kind).is_some())
        {
            return (
                kind_from_str(&hosted.kind),
                Some(term_id.clone()),
                hosted.session.clone(),
                Some(hosted.turn),
            );
        }
        (None, None, None, None)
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
        if self.core.read(cx).busy_agent_in_worktree(&path).is_none() {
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
        let (dialog_id, generation, worktree, repo, candidate, binding_and_atom, host_client) = {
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
            state.host_binding = None;
            *error = None;
            let wt = state.worktree.clone();
            let repo = state.repo.clone();
            let selected = state.selected_machine.clone();
            let generation = state.preflight_gen;
            let dialog_id = *id;

            let (candidates, host_client) = {
                let core = self.core.read(cx);
                (build_move_host_candidates(&repo.path, core), core.host.clone())
            };
            state.candidates = candidates;
            if selected.as_deref().is_none_or(|m| !state.candidates.iter().any(|c| c.machine == m))
            {
                state.selected_machine = state.candidates.first().map(|c| c.machine.clone());
            }
            let cand = state.selected_candidate().cloned();
            let binding_and_atom = cand.as_ref().and_then(|c| {
                let host_repo = c.linked_repo.clone()?;
                if !c.connected {
                    return None;
                }
                let (epoch, atom) = self.core.update(cx, |core, _| {
                    let ep = core.host_launch_epoch.get(&c.machine).copied().unwrap_or(0);
                    let atom = core.host_launch_epoch_atom(&c.machine);
                    (ep, atom)
                });
                Some((
                    HostTargetBinding {
                        machine: c.machine.clone(),
                        machine_id: c.machine_id.clone(),
                        target: c.target.clone(),
                        host_repo,
                        launch_epoch: epoch,
                    },
                    atom,
                ))
            });
            (dialog_id, generation, wt, repo, cand, binding_and_atom, host_client)
        };
        let agent_pick = self.pick_local_agent(&worktree.path, cx);
        cx.notify();

        let (agent_kind, agent_term_id, agent_session_id, agent_turn) = agent_pick;
        #[cfg(test)]
        let local_home = self.core.read(cx).home_override.clone().unwrap_or_else(home_dir);
        #[cfg(not(test))]
        let local_home = home_dir();
        let captured_binding = binding_and_atom.as_ref().map(|(b, _)| b.clone());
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
                        agent_turn,
                        &worktree.path,
                        local_home,
                    );
                    let host_res = match (&local_res, &candidate, binding_and_atom, &host_client) {
                        (Ok(local), Some(_), Some((binding, epoch_atom)), Some(host)) => {
                            let host_repo = binding.host_repo.clone();
                            let runner = BoundHcRunner { host: host.clone(), binding, epoch_atom };
                            Some(move_to_host::inspect_host(
                                &runner,
                                &host_repo,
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
                        if local.dirty_snapshot.files.is_empty() {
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
                        state.host_binding = captured_binding;
                        state.host_error = None;
                    }
                    Some(Err(err)) => {
                        state.host_inspect = None;
                        state.host_binding = None;
                        state.host_error = Some(err);
                    }
                    None => {
                        state.host_inspect = None;
                        state.host_binding = None;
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
                state.failed_binding = None;
                state.retry_run_prepare = false;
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
        let busy_agent = core.busy_agent_in_worktree(&state.worktree.path);
        let Some(cand) = state.selected_candidate() else {
            return vec![MoveBlocker::RepoNotLinked { machine: "any SSH host".to_owned() }];
        };
        let connected = core.machines.iter().any(|m| m.name == cand.machine && m.is_connected());
        let linked =
            core.host_folders.repos_linked_to(&state.repo.path).any(|r| r.machine == cand.machine);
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
            || state.host_binding.is_none()
        {
            return true;
        }
        !self.move_dialog_blockers(state, cx).is_empty()
    }

    /// Execute the move off the main thread: verify host binding -> push branch -> create &
    /// verify host worktree (gating on prepare script) -> complete on `AppCore` -> open host
    /// worktree & start host agent -> stop local agent ONLY once host agent confirms readiness.
    pub(super) fn submit_move_to_host(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (
            dialog_id,
            worktree,
            repo,
            binding,
            branch,
            shared_remote,
            worktree_name,
            approved_wip,
            retry_run_prepare,
            agent_offer,
            recent_commits,
            manager,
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
            let Some(binding) = state.host_binding.clone() else {
                return self.fail_dialog("Host preflight has not completed yet.", cx);
            };
            if let Err(err) =
                self.core.read(cx).verify_move_host_binding(&state.repo.path, &binding)
            {
                return self.fail_dialog(err, cx);
            }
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
                    MoveBlocker::NoSharedRemote { branch, machine: binding.machine }.message(),
                    cx,
                );
            };
            let Some(host_client) = self.core.read(cx).host.clone() else {
                return self.fail_dialog("herdr-core is not running.", cx);
            };
            // Clone only the `Arc` handle on the UI thread; never lock the manager mutex here.
            let manager = self.core.read(cx).manager.clone();
            let approved_wip = state.commit_wip.then_some(local.dirty_snapshot);
            (
                *id,
                state.worktree.clone(),
                state.repo.clone(),
                binding,
                branch,
                shared_remote,
                host_inspect.worktree_name,
                approved_wip,
                state.retry_run_prepare,
                state.agent_offer.clone(),
                local.recent_commits,
                manager,
                host_client,
            )
        };

        // Process-wide concurrency guard: stays reserved until completion, readiness, or failure.
        let (acquired, epoch_atom) = self.core.update(cx, |core, _| {
            let ok = core.moves_in_flight.insert(worktree.path.clone());
            let atom = core.host_launch_epoch_atom(&binding.machine);
            (ok, atom)
        });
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
        let local_repo_path = repo.path.clone();
        let binding_for_err = binding.clone();

        cx.spawn_in(window, async move |this, cx| {
            let result: Result<MoveExecutionOutcome, Box<MoveStepError>> = cx
                .background_executor()
                .spawn(async move {
                    // Read repo settings off the UI thread so the manager mutex never blocks paint.
                    let prepare_script = manager
                        .as_ref()
                        .map(|m| m.lock().repo_settings(&repo.path).prepare_script)
                        .unwrap_or_default();

                    let runner =
                        BoundHcRunner { host: host_client, binding: binding.clone(), epoch_atom };

                    // Verify live host registration BEFORE even creating a local WIP commit or pushing.
                    if let Err(err) = runner.verify_live() {
                        return Err(Box::new(MoveStepError {
                            message: err,
                            created_wip_commit: false,
                            pushed_branch: None,
                            created_host_worktree: None,
                            prepare_incomplete: false,
                            wip_drifted: false,
                        }));
                    }

                    // Step 2: Explicit-refspec, non-force local push bound to approved push URL & WIP snapshot.
                    let push = move_to_host::prepare_and_push_local(LocalPushParams {
                        local_worktree: Path::new(&worktree.path),
                        local_repo: Path::new(&repo.path),
                        expected_branch: &branch,
                        shared_remote: &shared_remote,
                        machine: &binding.machine,
                        approved_wip: approved_wip.as_ref(),
                    })?;

                    // Step 3: Create (or reuse) host worktree, run prepare (gating handover),
                    // and verify branch + HEAD after prepare completes.
                    let setup = move_to_host::setup_host_worktree(
                        &runner,
                        &binding.host_repo,
                        &shared_remote.host_name,
                        &worktree_name,
                        &push,
                        Some(&prepare_script),
                        retry_run_prepare,
                    )?;

                    // Step 4: Build structured hand-off prompt if an agent was open locally.
                    let handoff_prompt = agent_offer.kind.map(|kind| {
                        let ctx = HandoffContext {
                            repo_name: repo.name.clone(),
                            machine: binding.machine.clone(),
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
                        binding,
                        push,
                        setup,
                        agent_kind: agent_offer.kind,
                        local_agent_terminal_id: agent_offer.terminal_id,
                        local_agent_session: agent_offer.session_id,
                        local_agent_turn: agent_offer.turn,
                        handoff_prompt,
                    })
                })
                .await;

            match result {
                Ok(outcome) => {
                    // Always complete state persistence & handover setup on `AppCore`, even if
                    // the initiating window was closed while the move was running.
                    let core_res = core_handle.update(cx, |core, cx| {
                        core.complete_move_execution(
                            &local_wt_guard,
                            &local_repo_path,
                            outcome,
                            cx,
                        )
                    });
                    if let Ok(host_wt_path) = core_res {
                        let _ = this.update_in(cx, |this, window, cx| {
                            if matches!(&this.dialog, Some(DialogState { id, .. }) if *id == dialog_id)
                            {
                                this.close_dialog(window, cx);
                            }
                            this.select_worktree(&host_wt_path, window, cx);
                            cx.notify();
                        });
                    }
                }
                Err(step_err) => {
                    let message = step_err.describe();
                    let drifted = step_err.wip_drifted;
                    let prep_inc = step_err.prepare_incomplete;
                    // Release in-flight guard on failure directly on `AppCore`.
                    core_handle.update(cx, |core, cx| {
                        core.moves_in_flight.remove(&local_wt_guard);
                        cx.notify();
                    });
                    let updated_dialog = this
                        .update_in(cx, |this, _window, cx| {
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
                                *error = Some(message.clone());
                                state.failed_binding = Some(binding_for_err.clone());
                                state.retry_run_prepare = prep_inc;
                                state.last_step_error = Some(*step_err);
                                if drifted {
                                    state.commit_wip = false;
                                    this.refresh_move_preflight(cx);
                                    if let Some(DialogState { error, .. }) = &mut this.dialog {
                                        *error = Some(message.clone());
                                    }
                                }
                                cx.notify();
                                true
                            } else {
                                false
                            }
                        })
                        .unwrap_or(false);
                    if !updated_dialog {
                        // Initiating window closed or dialog dismissed: surface on AppCore.
                        core_handle.update(cx, |core, cx| {
                            core.show_notice(message, cx);
                            cx.notify();
                        });
                    }
                }
            }
        })
        .detach();
    }

    /// Safely abandon a host worktree created during a half-finished / failed move.
    /// Guards with `moves_in_flight`, re-verifies host identity, and never force-deletes.
    pub(super) fn abandon_failed_move_host_worktree(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (dialog_id, local_wt_path, local_repo_path, created, binding, host_client) = {
            let Some(DialogState { id, busy: false, dialog: Dialog::MoveToHost(state), .. }) =
                &self.dialog
            else {
                return;
            };
            let Some(created) =
                state.last_step_error.as_ref().and_then(|e| e.created_host_worktree.clone())
            else {
                return;
            };
            let Some(binding) = state.failed_binding.clone().or_else(|| state.host_binding.clone())
            else {
                return;
            };
            if binding.host_repo != created.host_repo {
                return self.fail_dialog("Host repository changed; refusing to abandon.", cx);
            }
            let Some(host_client) = self.core.read(cx).host.clone() else {
                return;
            };
            (
                *id,
                state.worktree.path.clone(),
                state.repo.path.clone(),
                created,
                binding,
                host_client,
            )
        };

        if let Err(err) = self.core.read(cx).verify_move_host_binding(&local_repo_path, &binding) {
            return self.fail_dialog(err, cx);
        }

        let (acquired, epoch_atom) = self.core.update(cx, |core, _| {
            let ok = core.moves_in_flight.insert(local_wt_path.clone());
            let atom = core.host_launch_epoch_atom(&binding.machine);
            (ok, atom)
        });
        if !acquired {
            return self.fail_dialog(MoveBlocker::MoveAlreadyInFlight.message(), cx);
        }

        if let Some(DialogState { busy, error, .. }) = &mut self.dialog {
            *busy = true;
            *error = None;
        }
        cx.notify();

        let core_handle = self.core.clone();
        let guard_path = local_wt_path.clone();

        cx.spawn_in(window, async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let runner = BoundHcRunner { host: host_client, binding, epoch_atom };
                    move_to_host::abandon_host_worktree(&runner, &created)
                })
                .await;

            core_handle.update(cx, |core, cx| {
                core.moves_in_flight.remove(&guard_path);
                cx.notify();
            });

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
                        state.commit_wip && !local.dirty_snapshot.files.is_empty(),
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

            // 3. Uncommitted changes & explicit WIP commit opt-in (ALL files exposed, scrollable).
            if !local.dirty_snapshot.files.is_empty() {
                let count = local.dirty_snapshot.files.len();
                let mut files_box = div()
                    .id("move-dirty-files-list")
                    .max_h(px(160.))
                    .overflow_y_scroll()
                    .p_2()
                    .rounded_md()
                    .bg(theme::mantle())
                    .border_1()
                    .border_color(theme::surface1())
                    .flex()
                    .flex_col()
                    .gap_1();
                for file in &local.dirty_snapshot.files {
                    files_box = files_box.child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::subtext1())
                            .child(format!("{} {}", file.status, file.path)),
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
                                    "Commit these {count} reviewed uncommitted {} as a work-in-progress commit on '{}' and push it",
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

            // Warn explicitly if any gitignored path is already tracked or force-staged in Git.
            if !local.dirty_snapshot.tracked_or_staged_ignored.is_empty() {
                let listed = local.dirty_snapshot.tracked_or_staged_ignored.join(", ");
                body = body.child(
                    div()
                        .p_2()
                        .rounded_md()
                        .border_1()
                        .border_color(theme::yellow().opacity(0.45))
                        .bg(theme::yellow().opacity(0.08))
                        .text_size(px(11.))
                        .text_color(theme::yellow())
                        .child(format!(
                            "Warning: these gitignored paths are already tracked or force-staged in Git and WILL be included in the push: {listed}"
                        )),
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
                if local.dirty_snapshot.tracked_or_staged_ignored.is_empty() {
                    "• Untracked gitignored files (such as .env or local secrets) are not copied over SSH; only committed Git contents travel through the shared remote."
                } else {
                    "• Untracked gitignored files are not copied over SSH, except the already-tracked/staged ignored paths warned above."
                },
                "• Your local worktree is kept on this Mac and marked as moved; its local agent stops only after the host agent confirms it is running.",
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
            let live = core.machines.iter().find(|m| m.name == machine);
            let connected = live.is_some_and(|m| m.is_connected());
            let machine_id = live.map(|m| m.id.clone()).unwrap_or_default();
            let target = live.map(|m| m.target.clone()).unwrap_or_default();
            let takes_work = core.host_folders.takes_work(&machine);
            let linked_repo = core
                .host_folders
                .repos_linked_to(local_repo)
                .find(|r| r.machine == machine)
                .map(|r| r.path.clone());
            HostCandidate { machine, machine_id, target, connected, takes_work, linked_repo }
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
    use tempest_core::hosts::HostRepo;
    use tempest_hc::{Machine, RunParams};
    use tempest_term::hosted::{LABEL_KIND, LABEL_TERMINAL, LABEL_WORKTREE};

    use super::super::AVAILABLE_COMMANDS;
    use super::super::agents::Hosted;
    use super::super::test_support::{add_second_worktree, app_on_repo, eventually, git};
    use crate::host_fs::test_support::ScratchHost;

    fn write_fake_ssh(dir: &Path) -> String {
        let script = dir.join("fake-ssh.sh");
        std::fs::write(&script, "#!/bin/sh\nshift\nexec /bin/sh -c \"$1\"\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script.to_string_lossy().into_owned()
    }

    fn setup_shared_remote_and_host_repo(
        scratch: &super::super::test_support::Scratch,
        far_home: &Path,
        view: &gpui_kit::Entity<AppView>,
        host: &ScratchHost,
        cx: &mut gpui_kit::VisualTestContext,
    ) -> (PathBuf, String, SourceRepo) {
        std::fs::write(scratch.repo.join(".gitignore"), ".env\n").unwrap();
        git(&scratch.repo, &["add", ".gitignore"]);
        git(&scratch.repo, &["commit", "-q", "-m", "ignore env"]);

        let bare = scratch.repo.parent().unwrap().join("remote.git");
        let bare_canon = {
            git(&scratch.repo, &["clone", "-q", "--bare", ".", &bare.display().to_string()]);
            bare.canonicalize().unwrap()
        };
        let fake_ssh = write_fake_ssh(scratch.repo.parent().unwrap());
        let shared_url = format!("ssh://git@example.test{}", bare_canon.display());
        git(&scratch.repo, &["config", "core.sshCommand", &fake_ssh]);
        git(&scratch.repo, &["remote", "add", "origin", &shared_url]);
        git(&scratch.repo, &["fetch", "-q", "origin"]);
        git(
            &scratch.repo,
            &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"],
        );

        std::fs::write(far_home.join(".gitconfig"), format!("[core]\n\tsshCommand = {fake_ssh}\n"))
            .unwrap();
        let host_repo = far_home.join("tempest/repos/app");
        std::fs::create_dir_all(host_repo.parent().unwrap()).unwrap();
        let out = std::process::Command::new("git")
            .args(["clone", "-q", &shared_url, &host_repo.display().to_string()])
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
                    origin: Some(shared_url.clone()),
                    managed: true,
                });
                repo
            })
        });
        (bare_canon, host_repo_str, repo)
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

    fn install_missing_claude_env(far_home: &Path) {
        let empty = far_home.join("empty-bin");
        std::fs::create_dir_all(&empty).unwrap();
        // Force PATH to only our empty directory so `/bin/sh -l -c "claude ..."` exits 127!
        let line = format!("export PATH=\"{}\"\n", empty.display());
        for rc in [".profile", ".zprofile", ".bash_profile", ".zshrc", ".bashrc"] {
            std::fs::write(far_home.join(rc), &line).unwrap();
        }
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

        view1.update_in(cx, |app, window, cx| app.run_command("window.new", window, cx));
        eventually(cx, "two windows open", |cx| core.read_with(cx, |c, _| c.windows.len() == 2));
        let (handle2, view2) = core.read_with(cx, |c, _| {
            let w = &c.windows[1];
            (w.handle, w.view.upgrade().unwrap())
        });

        let worktree = core.read_with(cx, |c, _| {
            c.worktrees.values().flatten().find(|w| w.path == feat_path).cloned().unwrap()
        });

        core.update(cx, |c, cx| {
            c.moves_in_flight.insert(feat_path.clone());
            cx.notify();
        });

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
            assert_eq!(local.dirty_snapshot.files.len(), 1);
            assert_eq!(local.dirty_snapshot.files[0].path, "draft.txt");

            let blockers = app.move_dialog_blockers(s, cx);
            assert!(blockers.iter().any(|b| matches!(b, MoveBlocker::DirtyWorktree { count: 1 })));
            assert!(
                blockers
                    .iter()
                    .any(|b| matches!(b, MoveBlocker::AgentBusy { needs_permission: false, .. }))
            );
            assert!(app.move_dialog_disabled(s, cx));
        });

        view.update_in(cx, |app, _, _| {
            if let Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) = &mut app.dialog {
                s.commit_wip = true;
            }
        });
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
    fn move_to_host_e2e_readiness_exit127_busy_revalidation_and_saved_layout(
        cx: &mut TestAppContext,
    ) {
        let Some(host) = ScratchHost::start_with_isolated_home("move-e2e") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let far_home = host.far_home.as_ref().unwrap().path().canonicalize().unwrap();
        let stub_log = install_stub_claude(&far_home);
        let (scratch, view, cx) = app_on_repo(cx);
        let (bare, _host_repo, repo) =
            setup_shared_remote_and_host_repo(&scratch, &far_home, &view, &host, cx);

        view.update_in(cx, |app, _, cx| {
            let mgr = app.core.read(cx).manager.clone().unwrap();
            let mut m = mgr.lock();
            let mut settings = m.repo_settings(&repo.path);
            settings.prepare_script = "echo prepared > .host-prepared".to_owned();
            m.save_repo_settings(&repo.path, &settings).unwrap();
        });

        let fake_local_home = tempfile::tempdir().unwrap();
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, _| {
                core.home_override = Some(fake_local_home.path().to_path_buf());
            });
        });

        // --- Part A: Hookless host keeps local agent running until explicit confirmation,
        //             AND positive provider readiness stops local agent after delayed startup ---
        let feat_a = add_second_worktree(&scratch, "feat-handoff", &view, cx);
        std::fs::write(Path::new(&feat_a).join("change.txt"), "hello host\n").unwrap();
        std::fs::write(Path::new(&feat_a).join(".env"), "SECRET=stay-on-mac\n").unwrap();

        let local_agent_id = uuid::Uuid::new_v4().to_string();
        let sid_a = "11111111-2222-4333-8444-555555555555";
        let local_started = host
            .client
            .run(RunParams {
                on: None,
                argv: vec!["/bin/sleep".into(), "30".into()],
                cwd: Some(feat_a.clone()),
                env: BTreeMap::new(),
                labels: BTreeMap::from([
                    ("tempest".to_owned(), "1".to_owned()),
                    (LABEL_TERMINAL.to_owned(), local_agent_id.clone()),
                    (LABEL_WORKTREE.to_owned(), feat_a.clone()),
                    (LABEL_KIND.to_owned(), "claude".to_owned()),
                    ("tempest.session".to_owned(), sid_a.to_owned()),
                ]),
                cols: 80,
                rows: 24,
            })
            .unwrap();

        let claude_proj =
            fake_local_home.path().join(".claude/projects").join(claude_project_dir_name(&feat_a));
        std::fs::create_dir_all(&claude_proj).unwrap();
        std::fs::write(
            claude_proj.join(format!("{sid_a}.jsonl")),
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
        // Wait until host worktree is selected and stub claude ran (raw shell Started fired).
        eventually(cx, "worktree A moved and stub claude launched", |cx| {
            view.read_with(cx, |app, cx| {
                if let Some(DialogState { error: Some(err), .. }) = &app.dialog {
                    panic!("dialog error during move A: {err}");
                }
                let core = app.core.read(cx);
                app.selected.as_deref() == Some(expected_host_wt_a.as_str())
                    && stub_log.exists()
                    && core.pending_move_handovers.values().any(|h| h.started)
            })
        });

        // Raw `/bin/sh` Started MUST NOT have killed the local agent yet!
        let host_term_id_a = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(
                core.locate_terminal_in_any(&feat_a, &local_agent_id).is_some(),
                "local agent must NOT be killed on raw shell Started before readiness"
            );
            // Source remains reserved in `moves_in_flight` during startup before settle/readiness!
            assert!(core.moves_in_flight.contains(&feat_a));
            core.pending_move_handovers.keys().next().cloned().unwrap()
        });

        // A real second move submission while handover is still pending MUST be refused!
        view.update_in(cx, |app, window, cx| {
            app.open_move_worktree_to_host(wt_a.clone(), window, cx);
            assert!(app.dialog.is_none());
            assert!(app.notice.as_deref().is_some_and(|n| n.contains("already being moved")));
        });

        // Verify host worktree contents, prepare script, no `.env`, and hand-off prompt!
        let host_dir_a = far_home.join("tempest/worktrees/repos-app/wt-feat-handoff");
        assert_eq!(std::fs::read_to_string(host_dir_a.join("change.txt")).unwrap(), "hello host\n");
        assert!(host_dir_a.join(".host-prepared").exists());
        assert!(!host_dir_a.join(".env").exists(), "ignored .env must not be copied");
        assert!(!far_home.join(".claude").exists());
        let args_a = std::fs::read_to_string(&stub_log).unwrap();
        assert!(args_a.contains("Implement retry backoff"), "{args_a}");
        assert!(args_a.contains("feat-handoff"), "{args_a}");

        // Now deliver positive provider readiness (`confirm_hosted_agent_ready`) -> stops local agent!
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                core.confirm_hosted_agent_ready(&expected_host_wt_a, &host_term_id_a, cx);
            });
        });

        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(core.pending_move_handovers.is_empty());
            assert!(!core.moves_in_flight.contains(&feat_a));
            let rec = core.moved_worktrees.get(&feat_a).expect("local worktree marked as moved");
            assert_eq!(rec.machine, host.machine);
            assert_eq!(rec.agent_carry.as_deref(), Some("handoff"));
            let notice = core.notice.as_deref().unwrap_or("");
            assert!(notice.contains("Stopped the local agent"), "{notice}");
        });
        eventually(cx, "local agent stopped in hc", |_| {
            host.client
                .list(&BTreeMap::from([(LABEL_TERMINAL.to_owned(), local_agent_id.clone())]))
                .map(|list| list.is_empty())
                .unwrap_or(false)
        });

        // Verify jumping from local worktree navigates back to the host worktree.
        view.update_in(cx, |app, window, cx| {
            app.select_worktree(&feat_a, window, cx);
            app.jump_to_moved_host_worktree(&feat_a, window, cx);
            assert_eq!(app.selected.as_deref(), Some(expected_host_wt_a.as_str()));
        });

        // --- Part B: Real host shell exiting 127 (missing claude binary) leaves local agent alive! ---
        install_missing_claude_env(&far_home);
        let feat_127 = add_second_worktree(&scratch, "feat-127", &view, cx);
        std::fs::write(Path::new(&feat_127).join("f127.txt"), "127\n").unwrap();
        git(Path::new(&feat_127), &["add", "f127.txt"]);
        git(Path::new(&feat_127), &["commit", "-q", "-m", "commit 127"]);

        let local_127_id = uuid::Uuid::new_v4().to_string();
        let local_127_started = host
            .client
            .run(RunParams {
                on: None,
                argv: vec!["/bin/sleep".into(), "30".into()],
                cwd: Some(feat_127.clone()),
                env: BTreeMap::new(),
                labels: BTreeMap::from([
                    ("tempest".to_owned(), "1".to_owned()),
                    (LABEL_TERMINAL.to_owned(), local_127_id.clone()),
                    (LABEL_WORKTREE.to_owned(), feat_127.clone()),
                    (LABEL_KIND.to_owned(), "claude".to_owned()),
                ]),
                cols: 80,
                rows: 24,
            })
            .unwrap();

        view.update_in(cx, |app, window, cx| {
            let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
            tab.terminal_id = Some(local_127_id.clone());
            let wt = app.core.update(cx, |core, _| {
                core.hosted.insert(
                    local_127_id.clone(),
                    Hosted {
                        address: local_127_started.address.clone(),
                        worktree: feat_127.clone(),
                        kind: "claude".into(),
                        pid: None,
                        state: Some("idle".into()),
                        labelled_at: 0,
                        turn: 1,
                        seen_turn: 1,
                        session: None,
                        instance: None,
                        created_ms: 1,
                    },
                );
                core.trees.insert(
                    feat_127.clone(),
                    tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(tab))),
                );
                core.worktrees.values().flatten().find(|w| w.path == feat_127).cloned().unwrap()
            });
            app.open_move_worktree_to_host(wt, window, cx);
        });
        eventually(cx, "preflight 127 finished", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) if !s.preflight_loading)
            })
        });
        view.update_in(cx, |app, window, cx| app.submit_move_to_host(window, cx));
        // Real `/bin/sh` fails to find `claude` and exits with status 127!
        eventually(cx, "real shell exit 127 detected and local agent kept", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                core.pending_move_handovers.is_empty()
                    && !core.moves_in_flight.contains(&feat_127)
                    && core
                        .notice
                        .as_deref()
                        .is_some_and(|n| n.contains("127") && n.contains("left running"))
            })
        });
        // Local agent tab AND live hc terminal MUST still be alive!
        view.read_with(cx, |app, cx| {
            assert!(app.core.read(cx).locate_terminal_in_any(&feat_127, &local_127_id).is_some());
        });
        let still_running = host
            .client
            .list(&BTreeMap::from([(LABEL_TERMINAL.to_owned(), local_127_id.clone())]))
            .unwrap();
        assert_eq!(still_running.len(), 1, "local agent must stay running after host exit 127");

        // --- Part C: Local agent becoming busy during move is NOT killed on readiness! ---
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                core.hosted.get_mut(&local_127_id).unwrap().state = Some("working".into());
                core.pending_move_handovers.insert(
                    "host-term-busy".into(),
                    PendingMoveHandover {
                        local_worktree: feat_127.clone(),
                        host_worktree: expected_host_wt_a.clone(),
                        machine: host.machine.clone(),
                        branch: "feat-127".into(),
                        agent_name: "Claude",
                        local_agent_terminal_id: Some(local_127_id.clone()),
                        local_agent_session: None,
                        local_agent_turn: Some(1),
                        agent_carry_description: "handoff".into(),
                        warnings: Vec::new(),
                        expect_hooks: true,
                        started: true,
                        awaiting_confirmation: false,
                    },
                );
                core.confirm_pending_move_handover_ready(&expected_host_wt_a, "host-term-busy", cx);
                assert!(core.locate_terminal_in_any(&feat_127, &local_127_id).is_some());
                assert!(
                    core.notice.as_deref().is_some_and(|n| n.contains("became active")),
                    "{:?}",
                    core.notice
                );
            });
        });

        // --- Part D: Reused host worktree preserves saved pane layout on hydrate! ---
        let saved_shell_tab = PaneTab::new(PaneTabKind::Shell, "Saved Shell");
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, cx| {
                // Save a tree for `expected_host_wt_a` in session_state, then drop it from `core.trees`
                // to simulate a reused host worktree not yet hydrated this run.
                let tree = tempest_core::pane::PaneNode::Leaf(tempest_core::pane::Pane::new(Some(
                    saved_shell_tab.clone(),
                )));
                core.trees.insert(expected_host_wt_a.clone(), tree);
                core.save_tree(&expected_host_wt_a, cx);
                core.trees.remove(&expected_host_wt_a);
                // Re-hydrate via ensure_worktree_tree as `complete_move_execution` does.
                core.ensure_worktree_tree(&expected_host_wt_a, cx);
                let hydrated = core.trees.get(&expected_host_wt_a).expect("hydrated tree");
                assert!(
                    hydrated.all_panes().iter().any(|p| {
                        p.tabs.iter().any(|t| t.label == "Saved Shell" && t.kind == PaneTabKind::Shell)
                    }),
                    "saved pane layout must be preserved before appending the new host agent tab: {hydrated:?}"
                );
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
    fn move_to_host_handles_push_rejected_host_drop_and_link_removal(cx: &mut TestAppContext) {
        let Some(host) = ScratchHost::start_with_isolated_home("move-err") else {
            eprintln!("skipped: hc is not installed");
            return;
        };
        let far_home = host.far_home.as_ref().unwrap().path().canonicalize().unwrap();
        let (scratch, view, cx) = app_on_repo(cx);
        let (bare, host_repo, repo) =
            setup_shared_remote_and_host_repo(&scratch, &far_home, &view, &host, cx);

        // 1. Push rejected (non-fast-forward on remote): local worktree untouched, lock released.
        let feat_rej = add_second_worktree(&scratch, "feat-rej", &view, cx);
        std::fs::write(Path::new(&feat_rej).join("a.txt"), "local\n").unwrap();
        git(Path::new(&feat_rej), &["add", "a.txt"]);
        git(Path::new(&feat_rej), &["commit", "-q", "-m", "local commit"]);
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

        // 2. Host link removed after preflight -> submit is refused and link is NOT resurrected.
        let feat_unlink = add_second_worktree(&scratch, "feat-unlink", &view, cx);
        std::fs::write(Path::new(&feat_unlink).join("u.txt"), "u\n").unwrap();
        git(Path::new(&feat_unlink), &["add", "u.txt"]);
        git(Path::new(&feat_unlink), &["commit", "-q", "-m", "unlink commit"]);
        let wt_unlink = view.read_with(cx, |app, cx| {
            app.core
                .read(cx)
                .worktrees
                .values()
                .flatten()
                .find(|w| w.path == feat_unlink)
                .cloned()
                .unwrap()
        });
        view.update_in(cx, |app, window, cx| app.open_move_worktree_to_host(wt_unlink, window, cx));
        eventually(cx, "preflight unlink finished", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::MoveToHost(s), .. }) if !s.preflight_loading)
            })
        });
        // Remove the host repo link while the dialog is open!
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders
                    .repos
                    .retain(|r| !(r.machine == host.machine && r.path == host_repo));
            });
            app.submit_move_to_host(window, cx);
        });
        view.read_with(cx, |app, cx| {
            let err = app.dialog.as_ref().and_then(|d| d.error.as_deref()).unwrap_or("");
            assert!(err.contains("not linked") || err.contains("removed"), "{err}");
            assert!(app.core.read(cx).host_folders.repos_linked_to(&repo.path).next().is_none());
        });

        // Restore link for test 3: Host unreachable mid-move (drop machine in hc before submit).
        view.update_in(cx, |app, _, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.add_repo(HostRepo {
                    machine: host.machine.clone(),
                    path: host_repo.clone(),
                    name: "app".to_owned(),
                    local_repo: Some(repo.path.clone()),
                    origin: None,
                    managed: true,
                });
            });
        });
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
        host.client.remove_machine(&host.machine).unwrap();
        view.update_in(cx, |app, window, cx| app.submit_move_to_host(window, cx));
        eventually(cx, "host unreachable mid-move reported", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { busy: false, error: Some(_), .. }))
            })
        });
        view.read_with(cx, |app, cx| {
            let err = app.dialog.as_ref().unwrap().error.as_deref().unwrap();
            assert!(err.contains("disconnected") || err.contains("rebound"), "{err}");
            assert!(err.contains("left untouched"), "{err}");
            assert!(app.core.read(cx).moves_in_flight.is_empty());
        });
    }
}
