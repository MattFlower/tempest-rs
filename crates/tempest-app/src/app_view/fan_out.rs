//! Multi-agent fan-out in the main window: starting a run from the dialog,
//! comparing contestants in [`FanOutView`], opening an agent tab / since-trunk
//! diff / PR, keeping one contestant safely, and marking run worktrees lightly
//! in the sidebar.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use gpui_kit::assets::IconName;
use gpui_kit::component::input::{InputState, TextareaState};
use gpui_kit::component::{Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, SharedString, Window, div, px};
use tempest_control::service::{Caller, Control};
use tempest_control::types::LaunchAgentParams;
use tempest_core::attention::Activity;
use tempest_core::fan_out::{
    CleanupDisposition, ContestantCleanupInput, ContestantSpec, FanOutContestant, FanOutRun,
    FanOutStore, MAX_CONTESTANTS, MIN_CONTESTANTS, WorktreeIdentity, plan_keep_cleanup, plan_run,
    reserve_agent_slots,
};
use tempest_core::pane::{Pane, PaneNode, PaneTab};
use tempest_core::types::{AgentKind, VcsType};
use tempest_core::vcs::BaseSpec;
use tempest_core::worktree::{Worktree, holds};

use super::AppView;
use super::dialogs::{Dialog, DialogState, FanOutBaseChoice, FanOutContestantRow};
use crate::fan_out_view::{ContestantLive, ContestantStatus, FanOutView, FanOutViewEvent};
use crate::theme;

/// Per-tab launch overrides (prompt, model, effort) used when a tab starts
/// locally without an already-launched herdr-core terminal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct AgentLaunchOverride {
    pub prompt: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// One sibling worktree queued for user-confirmed deletion by "Keep this one".
/// Clean/dirty state and busy state are re-sampled freshly right before opening
/// each confirmation dialog so sequential deletions never act on stale snapshots.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct KeepDeleteCandidate {
    pub worktree: Worktree,
    pub expected_identity: Option<WorktreeIdentity>,
}

fn keep_dirty_warning(has_uncommitted: Option<bool>) -> Option<String> {
    match has_uncommitted {
        Some(false) => None,
        Some(true) => Some(
            "This worktree has uncommitted changes that will be permanently discarded.".to_owned(),
        ),
        None => Some(
            "Could not verify whether this worktree has uncommitted changes. Confirm below before deleting."
                .to_owned(),
        ),
    }
}

/// Commands that leave the Compare Agent Runs view open (same rule as Worktree Manager).
pub(super) fn keeps_fan_out_view(command_id: &str) -> bool {
    matches!(
        command_id,
        "fan-out.compare"
            | "fan-out.start"
            | "palette.toggle"
            | "palette.files"
            | "palette.recent-files"
            | "find-in-files"
            | "open-settings"
            | "notifications.toggle-silence"
            | "add-repo"
            | "clone-repo"
            | "add-host"
            | "install-herdr-core"
            | "check-for-updates"
    )
}

impl AppView {
    /// Number of currently live coding-agent terminals across all worktrees,
    /// used to enforce the global concurrent-agent cap.
    pub(super) fn live_agent_count(&self) -> usize {
        let hosted_live = self
            .hosted
            .values()
            .filter(|h| matches!(h.kind.as_str(), "claude" | "codex" | "pi" | "antigravity"))
            .count();
        if self.host.is_some() {
            return hosted_live;
        }
        // Without herdr-core (TEMPEST_NO_DAEMON=1 or harness tests), count
        // hosted entries plus any live local agent tabs not already in hosted.
        let mut count = hosted_live;
        for (wt_path, tree) in &self.trees {
            for pane in tree.all_panes() {
                for tab in &pane.tabs {
                    if tab.kind.is_agent()
                        && tab.is_alive
                        && tab.terminal_id.as_deref().is_some_and(|id| {
                            !self.hosted.contains_key(id)
                                && self.terminals.contains_key(&(wt_path.clone(), id.to_owned()))
                        })
                    {
                        count += 1;
                    }
                }
            }
        }
        count
    }

    /// True if any agent running in `worktree_path` is currently working,
    /// awaiting input, or alive with unknown activity (e.g. Pi or hookless
    /// agents — never safe to delete until stopped).
    pub(super) fn is_worktree_agent_busy(&self, worktree_path: &str) -> bool {
        let hosted_busy = self.hosted.values().any(|h| {
            h.worktree == worktree_path
                && matches!(h.kind.as_str(), "claude" | "codex" | "pi" | "antigravity")
                && matches!(h.activity(), Some(Activity::Working | Activity::NeedsInput) | None)
        });
        if hosted_busy {
            return true;
        }
        if self.attention.active().into_iter().any(|agent| {
            agent.subject.worktree_path == worktree_path
                && matches!(agent.state, Activity::Working | Activity::NeedsInput)
        }) {
            return true;
        }
        // Any live local (non-hosted) agent terminal in this worktree has no
        // hook state, so treat it as unsafe to delete while running.
        self.trees.get(worktree_path).is_some_and(|tree| {
            tree.all_panes().into_iter().any(|pane| {
                pane.tabs.iter().any(|tab| {
                    tab.kind.is_agent()
                        && tab.is_alive
                        && tab.terminal_id.as_deref().is_some_and(|id| {
                            !self.hosted.contains_key(id)
                                && self
                                    .terminals
                                    .contains_key(&(worktree_path.to_owned(), id.to_owned()))
                        })
                })
            })
        })
    }

    /// True if any built-in editor buffer belonging to `worktree_path` has
    /// unsaved edits in memory.
    pub(super) fn has_unsaved_editors_in_worktree(&self, worktree_path: &str, cx: &App) -> bool {
        if let Some(tree) = self.trees.get(worktree_path) {
            for pane in tree.all_panes() {
                for tab in &pane.tabs {
                    if self.editors.get(&tab.id).is_some_and(|ed| ed.read(cx).is_dirty()) {
                        return true;
                    }
                }
            }
        }
        let wt_root = Path::new(worktree_path);
        self.editors.values().any(|ed| {
            let editor = ed.read(cx);
            editor.is_dirty() && editor.path().starts_with(wt_root)
        })
    }

    /// Build the live status snapshot for every contestant across all stored runs.
    fn collect_contestant_live(&self) -> HashMap<String, ContestantLive> {
        let mut out = HashMap::new();
        for run in &self.fan_out_runs {
            for contestant in &run.contestants {
                if out.contains_key(&contestant.worktree_path) {
                    continue;
                }
                let exists =
                    self.worktrees.values().flatten().any(|wt| wt.path == contestant.worktree_path);
                let status = self
                    .contestant_status(&contestant.worktree_path, contestant.agent_id.as_deref());
                let checks_summary = self.cheap_checks_summary(&contestant.worktree_path);
                out.insert(
                    contestant.worktree_path.clone(),
                    ContestantLive { status, checks_summary, worktree_exists: exists },
                );
            }
        }
        out
    }

    fn contestant_status(&self, worktree_path: &str, agent_id: Option<&str>) -> ContestantStatus {
        let hosted = agent_id.and_then(|id| self.hosted.get(id)).or_else(|| {
            self.hosted.values().find(|h| {
                h.worktree == worktree_path
                    && matches!(h.kind.as_str(), "claude" | "codex" | "pi" | "antigravity")
            })
        });
        let Some(hosted) = hosted else {
            return ContestantStatus::NotRunning;
        };
        match hosted.activity() {
            Some(Activity::NeedsInput) => ContestantStatus::NeedsInput,
            Some(Activity::Working) => ContestantStatus::Working,
            Some(Activity::DoneUnseen) => ContestantStatus::Done,
            Some(Activity::Idle) if hosted.turn > 0 => ContestantStatus::Done,
            Some(Activity::Idle) | None => ContestantStatus::Idle,
        }
    }

    /// Cheaply known GitHub check status from `pr_details`, if already fetched
    /// for this worktree. Never invents or guesses test results.
    fn cheap_checks_summary(&self, worktree_path: &str) -> Option<String> {
        let (_, detail) = self.pr_details.get(worktree_path)?;
        let detail = detail.as_ref()?;
        let total = detail.checks_passed.saturating_add(detail.checks_failed);
        if total == 0 {
            return None;
        }
        if detail.checks_failed > 0 {
            Some(format!(
                "PR checks: {} failing ({}/{} passed)",
                detail.checks_failed, detail.checks_passed, total
            ))
        } else {
            Some(format!("PR checks: {}/{} passed", detail.checks_passed, total))
        }
    }

    /// Open the "Run with Several Agents" dialog for `repo_id` (or the selected
    /// worktree's repository). Refuses clearly on SSH host folders.
    pub(super) fn open_fan_out_dialog(
        &mut self,
        repo_id: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if repo_id.is_none() && self.selected_host().is_some() {
            self.notice = Some(
                "Running several agents at once is not supported on SSH host folders.".to_owned(),
            );
            cx.notify();
            return;
        }
        let current_worktree = self
            .selected
            .as_deref()
            .and_then(|path| self.worktrees.values().flatten().find(|wt| wt.path == path).cloned());
        let repo = match repo_id {
            Some(id) => self.repos.iter().find(|r| r.id == id).cloned(),
            None => current_worktree
                .as_ref()
                .and_then(|wt| self.repos.iter().find(|r| r.path == wt.repo_path).cloned())
                .or_else(|| self.repos.first().cloned()),
        };
        let Some(repo) = repo else {
            self.notice = Some("Add a repository first to run several agents.".to_owned());
            cx.notify();
            return;
        };
        let current_for_repo = current_worktree.filter(|wt| wt.repo_path == repo.path);

        let prompt = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Describe the task to send to every contestant…")
        });
        let name = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Optional run name (derived from prompt)")
        });
        let branch = cx.new(|cx| InputState::new(window, cx).placeholder("Branch or ref"));

        let make_row =
            |agent: AgentKind, window: &mut Window, cx: &mut Context<Self>| FanOutContestantRow {
                agent,
                model: cx.new(|cx| InputState::new(window, cx).placeholder("default model")),
                effort: cx.new(|cx| InputState::new(window, cx).placeholder("effort")),
            };
        let contestants = ContestantSpec::defaults()
            .into_iter()
            .map(|spec| make_row(spec.agent, window, cx))
            .collect();

        let repo_id = repo.id.clone();
        self.open_dialog(
            Dialog::FanOut {
                repo,
                prompt,
                name,
                base_choice: FanOutBaseChoice::Trunk,
                branch,
                branches: Vec::new(),
                current_worktree: current_for_repo,
                contestants,
                scroll: gpui_kit::ScrollHandle::new(),
            },
            window,
            cx,
        );

        let Some(manager) = self.manager.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let listed = {
                let repo_id = repo_id.clone();
                cx.background_executor()
                    .spawn(async move { manager.lock().branches(&repo_id) })
                    .await
            };
            let _ = this.update(cx, |this, cx| {
                if let Some(DialogState { dialog: Dialog::FanOut { repo, branches, .. }, .. }) =
                    &mut this.dialog
                    && repo.id == repo_id
                {
                    *branches = listed;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn fan_out_add_contestant(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(DialogState { busy: false, dialog: Dialog::FanOut { contestants, .. }, .. }) =
            &self.dialog
        else {
            return;
        };
        if contestants.len() >= MAX_CONTESTANTS {
            return;
        }
        let next_agent = match contestants.len() {
            0 => AgentKind::Claude,
            1 => AgentKind::Codex,
            2 => AgentKind::Antigravity,
            3 => AgentKind::Pi,
            _ => AgentKind::Claude,
        };
        let row = FanOutContestantRow {
            agent: next_agent,
            model: cx.new(|cx| InputState::new(window, cx).placeholder("default model")),
            effort: cx.new(|cx| InputState::new(window, cx).placeholder("effort")),
        };
        if let Some(DialogState { dialog: Dialog::FanOut { contestants, .. }, .. }) =
            &mut self.dialog
        {
            contestants.push(row);
            cx.notify();
        }
    }

    pub(super) fn fan_out_remove_contestant(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(DialogState { busy: false, dialog: Dialog::FanOut { contestants, .. }, .. }) =
            &mut self.dialog
            && contestants.len() > MIN_CONTESTANTS
            && index < contestants.len()
        {
            contestants.remove(index);
            cx.notify();
        }
    }

    /// Validate and execute a `Dialog::FanOut` submission off the main thread.
    pub(super) fn submit_fan_out_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(manager) = self.manager.clone() else {
            return;
        };
        if self.live && self.host.is_none() {
            return self.fail_dialog(
                "Running several agents in parallel requires herdr-core (hc). Start Tempest with herdr-core enabled to use fan-out.",
                cx,
            );
        }
        let (dialog_id, repo, prompt_text, explicit_name, base_spec, specs, current_worktree) = {
            let Some(state) = &self.dialog else {
                return;
            };
            let Dialog::FanOut {
                repo,
                prompt,
                name,
                base_choice,
                branch,
                current_worktree,
                contestants,
                ..
            } = &state.dialog
            else {
                return;
            };
            let prompt_text = prompt.read(cx).value().to_string();
            let name_text = name.read(cx).value().trim().to_owned();
            let explicit_name = (!name_text.is_empty()).then_some(name_text);
            let base_spec = match base_choice {
                FanOutBaseChoice::Trunk => BaseSpec::Trunk,
                FanOutBaseChoice::CurrentHead => BaseSpec::CurrentHead,
                FanOutBaseChoice::Branch => {
                    let b = branch.read(cx).value().trim().to_owned();
                    match BaseSpec::parse_cli(&b) {
                        Ok(BaseSpec::Ref(r)) => BaseSpec::Ref(r),
                        Ok(other) => other,
                        Err(err) => return self.fail_dialog(err, cx),
                    }
                }
            };
            let specs: Vec<ContestantSpec> = contestants
                .iter()
                .map(|row| {
                    ContestantSpec::new(
                        row.agent,
                        Some(row.model.read(cx).value().to_string()),
                        Some(row.effort.read(cx).value().to_string()),
                    )
                })
                .collect();
            (
                state.id,
                repo.clone(),
                prompt_text,
                explicit_name,
                base_spec,
                specs,
                current_worktree.clone(),
            )
        };

        let snapshot_running_agents = self.live_agent_count();
        let max_concurrent = self.config.max_concurrent_agents;
        let existing_wt: Vec<String> = self
            .worktrees
            .get(&repo.id)
            .map(|list| list.iter().map(|wt| wt.name.clone()).collect())
            .unwrap_or_default();

        // Fail fast on obvious validation / cap errors before spinning up background work.
        if let Err(err) = plan_run(
            &prompt_text,
            explicit_name.as_deref(),
            base_spec.clone(),
            specs.clone(),
            &existing_wt,
            &[],
            snapshot_running_agents,
            max_concurrent,
        ) {
            return self.fail_dialog(err.to_string(), cx);
        }

        if let Some(state) = &mut self.dialog {
            state.busy = true;
            state.error = None;
        }
        cx.notify();

        let paths = self.paths.clone();
        let host = self.host.clone();
        let hook_binary = self.hook_binary.clone();
        let live_mode = self.live;
        let current_path = current_worktree.map(|wt| PathBuf::from(wt.path));

        struct FanOutOutcome {
            repo_id: String,
            worktrees: Option<Vec<Worktree>>,
            all_runs: Option<Vec<FanOutRun>>,
            created_tabs: Vec<(String, PaneTab, Option<AgentLaunchOverride>)>,
            result: Result<FanOutRun, String>,
        }

        cx.spawn_in(window, async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let running_agents = if let Some(session_host) = &host {
                        let caller = Caller {
                            agent_id: None,
                            worktree_path: None,
                            cwd: repo.path.clone(),
                            hc_terminal: None,
                            host: None,
                        };
                        let control =
                            Control::new(session_host.client().clone(), paths.clone(), caller);
                        match control.live_agent_count() {
                            Ok(count) => count,
                            Err(err) => {
                                return FanOutOutcome {
                                    repo_id: repo.id,
                                    worktrees: None,
                                    all_runs: None,
                                    created_tabs: Vec::new(),
                                    result: Err(err.message),
                                };
                            }
                        }
                    } else {
                        snapshot_running_agents
                    };

                    let plan_and_base = (|| -> Result<_, String> {
                        let mgr = manager.lock();
                        let existing_worktrees: Vec<String> =
                            mgr.worktrees(&repo.id).into_iter().map(|wt| wt.name).collect();
                        let existing_branches = mgr.branches(&repo.id);
                        let plan = plan_run(
                            &prompt_text,
                            explicit_name.as_deref(),
                            base_spec,
                            specs,
                            &existing_worktrees,
                            &existing_branches,
                            running_agents,
                            max_concurrent,
                        )
                        .map_err(|e| e.to_string())?;
                        let resolved = mgr
                            .resolve_base(&repo.id, &plan.base, current_path.as_deref())
                            .map_err(|e| e.0)?;
                        Ok((plan, resolved))
                    })();
                    let (plan, resolved_base) = match plan_and_base {
                        Ok(pair) => pair,
                        Err(err) => {
                            return FanOutOutcome {
                                repo_id: repo.id,
                                worktrees: None,
                                all_runs: None,
                                created_tabs: Vec::new(),
                                result: Err(err),
                            };
                        }
                    };

                    let mut reservation = match reserve_agent_slots(
                        &paths,
                        running_agents,
                        plan.contestants.len(),
                        max_concurrent,
                    ) {
                        Ok(guard) => guard,
                        Err(err) => {
                            return FanOutOutcome {
                                repo_id: repo.id,
                                worktrees: None,
                                all_runs: None,
                                created_tabs: Vec::new(),
                                result: Err(err.to_string()),
                            };
                        }
                    };

                    // Fail before side effects if `fan-out-runs.json` is corrupt.
                    if let Err(err) = FanOutStore::load_strict(&paths) {
                        return FanOutOutcome {
                            repo_id: repo.id,
                            worktrees: None,
                            all_runs: None,
                            created_tabs: Vec::new(),
                            result: Err(format!("Cannot start fan-out run: {err}")),
                        };
                    }

                    let mut run = FanOutRun {
                        id: uuid::Uuid::new_v4().to_string(),
                        name: plan.run_name,
                        repo_id: repo.id.clone(),
                        repo_path: repo.path.clone(),
                        repo_name: repo.name.clone(),
                        prompt: plan.prompt.clone(),
                        base_label: resolved_base.label,
                        base_commit: resolved_base.commit.clone(),
                        created_at_ms: tempest_core::time::now_ms(),
                        kept_worktree_path: None,
                        contestants: Vec::with_capacity(plan.contestants.len()),
                    };
                    let mut created_tabs: Vec<(String, PaneTab, Option<AgentLaunchOverride>)> =
                        Vec::new();
                    let mut latest_runs: Option<Vec<FanOutRun>> = None;

                    let mcp_binary = hook_binary
                        .as_deref()
                        .and_then(|hook| Some(hook.parent()?.join("tempest")))
                        .filter(|p| p.is_file());

                    for planned in plan.contestants {
                        let created = {
                            let mut mgr = manager.lock();
                            mgr.create_worktree_at(
                                &repo.id,
                                &planned.worktree_name,
                                &planned.branch_name,
                                &resolved_base.commit,
                            )
                        };
                        let created = match created {
                            Ok(created) => created,
                            Err(err) => {
                                let worktrees = (!run.contestants.is_empty())
                                    .then(|| manager.lock().worktrees(&repo.id));
                                return FanOutOutcome {
                                    repo_id: repo.id,
                                    worktrees,
                                    all_runs: latest_runs,
                                    created_tabs,
                                    result: Err(err.0),
                                };
                            }
                        };

                        let worktree_identity =
                            WorktreeIdentity::capture(Path::new(&created.worktree.path));
                        let (agent_id, launch_error, prestarted, launch_override) =
                            if let Some(session_host) = &host {
                                // Live app with herdr-core: launch through the exact same
                                // `Control::launch` path so hooks, MCP, keychain env vars,
                                // and labels match every other agent and all contestants
                                // start working immediately in parallel.
                                let caller = Caller {
                                    agent_id: None,
                                    worktree_path: Some(created.worktree.path.clone()),
                                    cwd: created.worktree.path.clone(),
                                    hc_terminal: None,
                                    host: None,
                                };
                                let mut control = Control::new(
                                    session_host.client().clone(),
                                    paths.clone(),
                                    caller,
                                );
                                control.hook_binary = hook_binary.clone();
                                control.mcp_binary = mcp_binary.clone();
                                control.mcp_hint = mcp_binary.is_some();
                                match control.launch(LaunchAgentParams {
                                    agent: Some(planned.spec.agent),
                                    prompt: Some(plan.prompt.clone()),
                                    worktree: Some(created.worktree.path.clone()),
                                    cwd_fallback: None,
                                    model: planned.spec.model.clone(),
                                    effort: planned.spec.effort.clone(),
                                    plan_mode: false,
                                    label: Some(planned.tab_label.clone()),
                                    focus: false,
                                    from_agent_id: None,
                                    no_header: true,
                                }) {
                                    Ok(launched) => {
                                        reservation.consume_one();
                                        (Some(launched.id), None, true, None)
                                    }
                                    Err(err) => (None, Some(err.message), false, None),
                                }
                            } else {
                                // Harness tests (`live_mode = false`): allocate the tab's
                                // terminal id without spawning a real agent.
                                reservation.consume_one();
                                let id = uuid::Uuid::new_v4().to_string();
                                let ov = live_mode.then(|| AgentLaunchOverride {
                                    prompt: Some(plan.prompt.clone()),
                                    model: planned.spec.model.clone(),
                                    effort: planned.spec.effort.clone(),
                                });
                                (Some(id), None, false, ov)
                            };

                        if let Some(tid) = &agent_id {
                            let mut tab = PaneTab::new(
                                planned.spec.agent.to_pane_tab_kind(),
                                planned.tab_label.clone(),
                            );
                            tab.terminal_id = Some(tid.clone());
                            tab.reattach = prestarted;
                            created_tabs.push((
                                created.worktree.path.clone(),
                                tab,
                                launch_override,
                            ));
                        }

                        run.contestants.push(FanOutContestant {
                            id: uuid::Uuid::new_v4().to_string(),
                            agent: planned.spec.agent,
                            model: planned.spec.model,
                            effort: planned.spec.effort,
                            worktree_id: created.worktree.id,
                            worktree_name: created.worktree.name,
                            worktree_path: created.worktree.path,
                            worktree_identity,
                            branch_name: planned.branch_name,
                            agent_id,
                            prepare_error: created.prepare_error,
                            launch_error,
                        });

                        // Checkpoint after each contestant so partial runs are
                        // never lost if a later worktree fails.
                        match FanOutStore::append_run(&paths, run.clone()) {
                            Ok(store) => latest_runs = Some(store.runs),
                            Err(err) => {
                                let worktrees = Some(manager.lock().worktrees(&repo.id));
                                return FanOutOutcome {
                                    repo_id: repo.id,
                                    worktrees,
                                    all_runs: latest_runs,
                                    created_tabs,
                                    result: Err(format!("Could not save run record: {err}")),
                                };
                            }
                        }
                    }

                    let worktrees = Some(manager.lock().worktrees(&repo.id));
                    FanOutOutcome {
                        repo_id: repo.id,
                        worktrees,
                        all_runs: latest_runs,
                        created_tabs,
                        result: Ok(run),
                    }
                })
                .await;

            let _ = this.update_in(cx, |this, window, cx| {
                // Always reconcile any worktrees, tabs, and runs that were
                // created before an error or before the dialog was dismissed.
                let reconciled = outcome.worktrees.is_some()
                    || outcome.all_runs.is_some()
                    || !outcome.created_tabs.is_empty();
                if let Some(worktrees) = outcome.worktrees {
                    this.worktrees.insert(outcome.repo_id, worktrees);
                }
                if let Some(all_runs) = outcome.all_runs {
                    this.fan_out_runs = all_runs;
                }
                for (wt_path, tab, launch_override) in outcome.created_tabs {
                    if let (Some(ov), Some(tid)) = (launch_override, tab.terminal_id.clone()) {
                        this.launch_overrides.insert((wt_path.clone(), tid), ov);
                    }
                    let pane = Pane::new(Some(tab));
                    let pane_id = pane.id.clone();
                    this.trees.insert(wt_path.clone(), PaneNode::Leaf(pane));
                    this.focused_panes.insert(wt_path, pane_id);
                }
                if reconciled {
                    this.schedule_save(cx);
                }

                let same_dialog = this.dialog.as_ref().is_some_and(|state| state.id == dialog_id);
                match outcome.result {
                    Ok(run) => {
                        if same_dialog {
                            this.dialog = None;
                            this.open_fan_out_view(Some(run.id), window, cx);
                        } else {
                            this.notice = Some(format!(
                                "Started fan-out run '{}' ({} contestants).",
                                run.name,
                                run.contestants.len()
                            ));
                            cx.notify();
                        }
                    }
                    Err(error) => {
                        if same_dialog {
                            this.fail_dialog(error, cx);
                        } else {
                            this.notice = Some(error);
                            cx.notify();
                        }
                    }
                }
            });
        })
        .detach();
    }

    // --- Compare Agent Runs overlay view ---

    pub(super) fn toggle_fan_out_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.fan_out_view.is_some() {
            self.close_fan_out_view(window, cx);
        } else {
            self.open_fan_out_view(None, window, cx);
        }
    }

    pub(super) fn open_fan_out_view(
        &mut self,
        select_run_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(manager) = self.manager.clone() else {
            return;
        };
        // Putting other window-covering overlays away first.
        self.set_code_review_open(false, window, cx);
        self.worktree_manager = None;

        if let Some(existing) = self.fan_out_view.clone() {
            if let Some(run_id) = select_run_id {
                existing.update(cx, |view, cx| view.select_run(&run_id, cx));
            }
            self.reload_fan_out_runs(cx);
            cx.notify();
            return;
        }

        let runs = self.fan_out_runs.clone();
        let live = self.collect_contestant_live();
        let view = cx.new(|cx| FanOutView::new(runs, select_run_id.clone(), live, manager, cx));
        cx.subscribe_in(
            &view,
            window,
            |this, _, event: &FanOutViewEvent, window, cx| match event {
                FanOutViewEvent::StartNewRun => this.open_fan_out_dialog(None, window, cx),
                FanOutViewEvent::GoToAgent { worktree_path, agent_id } => {
                    this.go_to_contestant_agent(
                        &worktree_path.clone(),
                        agent_id.clone(),
                        window,
                        cx,
                    );
                }
                FanOutViewEvent::OpenDiff { worktree_path } => {
                    this.open_contestant_diff(&worktree_path.clone(), window, cx);
                }
                FanOutViewEvent::OpenPr { worktree_path } => {
                    this.open_contestant_pr(&worktree_path.clone(), window, cx);
                }
                FanOutViewEvent::KeepContestant { run_id, worktree_path } => {
                    this.keep_contestant(run_id.clone(), worktree_path.clone(), window, cx);
                }
                FanOutViewEvent::RemoveRunRecord { run_id } => {
                    this.remove_fan_out_run_record(run_id.clone(), cx);
                }
                FanOutViewEvent::Close => this.close_fan_out_view(window, cx),
            },
        )
        .detach();
        self.fan_out_view = Some(view);
        self.focus.focus(window, cx);
        self.reload_fan_out_runs(cx);
        cx.notify();
    }

    pub(super) fn close_fan_out_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.fan_out_view.take().is_some() {
            self.focus_current_tab(window, cx);
            cx.notify();
        }
    }

    /// Reload `fan-out-runs.json` off the main thread so runs created via the
    /// `tempest run fan-out` CLI appear in the UI seamlessly.
    pub(super) fn reload_fan_out_runs(&mut self, cx: &mut Context<Self>) {
        let paths = self.paths.clone();
        cx.spawn(async move |this, cx| {
            let store =
                cx.background_executor().spawn(async move { FanOutStore::load(&paths) }).await;
            let _ = this.update(cx, |this, cx| {
                if this.fan_out_runs != store.runs {
                    this.fan_out_runs = store.runs;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Push live runs and attention state into [`FanOutView`] if open.
    pub(super) fn sync_fan_out_view(&mut self, cx: &mut Context<Self>) {
        let Some(view) = self.fan_out_view.clone() else {
            return;
        };
        let live = self.collect_contestant_live();
        view.update(cx, |view, cx| view.sync(&self.fan_out_runs, live, cx));
    }

    fn remove_fan_out_run_record(&mut self, run_id: String, cx: &mut Context<Self>) {
        let paths = self.paths.clone();
        self.fan_out_runs.retain(|r| r.id != run_id);
        cx.spawn(async move |this, cx| {
            let updated = cx
                .background_executor()
                .spawn(async move {
                    FanOutStore::update_locked(&paths, |store| {
                        store.remove_run(&run_id);
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Ok(store) = updated {
                    this.fan_out_runs = store.runs;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    // --- Contestant actions ---

    fn go_to_contestant_agent(
        &mut self,
        worktree_path: &str,
        agent_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_worktree(worktree_path, window, cx);
        self.vcs_mode.remove(worktree_path);
        // Find the contestant's agent tab (by recorded terminal/agent id, else first agent tab).
        let target_tab = self.trees.get(worktree_path).and_then(|tree| {
            for pane in tree.all_panes() {
                if let Some(wanted) = agent_id.as_deref()
                    && let Some(tab) =
                        pane.tabs.iter().find(|tab| tab.terminal_id.as_deref() == Some(wanted))
                {
                    return Some((pane.id.clone(), tab.id.clone()));
                }
            }
            for pane in tree.all_panes() {
                if let Some(tab) = pane.tabs.iter().find(|tab| tab.kind.is_agent()) {
                    return Some((pane.id.clone(), tab.id.clone()));
                }
            }
            None
        });
        if let Some((pane_id, tab_id)) = target_tab {
            self.select_tab(&pane_id, &tab_id, window, cx);
        }
        cx.notify();
    }

    fn open_contestant_diff(
        &mut self,
        worktree_path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_worktree(worktree_path, window, cx);
        self.show_vcs_since_trunk(worktree_path, window, cx);
    }

    fn open_contestant_pr(
        &mut self,
        worktree_path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_worktree(worktree_path, window, cx);
        self.open_or_update_pr(false, window, cx);
    }

    /// Keep `kept_worktree_path` and offer to delete the other contestants'
    /// worktrees one by one through the existing Archive/Delete confirmation
    /// dialog (never silently, never a busy agent's, never one with unsaved
    /// editors, never a replaced path, and requiring explicit confirmation for
    /// any worktree with uncommitted changes).
    pub(super) fn keep_contestant(
        &mut self,
        run_id: String,
        kept_worktree_path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(run) = self.fan_out_runs.iter().find(|r| r.id == run_id).cloned() else {
            return;
        };
        let Some(manager) = self.manager.clone() else {
            return;
        };
        let all_worktrees: Vec<Worktree> = self.worktrees.values().flatten().cloned().collect();
        let kept_name = run
            .contestants
            .iter()
            .find(|c| c.worktree_path == kept_worktree_path)
            .map(|c| c.worktree_name.clone())
            .unwrap_or_else(|| kept_worktree_path.clone());
        let view_id = self.fan_out_view.as_ref().map(|v| v.entity_id());

        // Snapshot live busy, unsaved-editor, identity & nested info before moving off-thread.
        struct SiblingSnapshot {
            worktree: Option<Worktree>,
            path: String,
            name: String,
            expected_identity: Option<WorktreeIdentity>,
            holds_nested: Vec<String>,
            agent_busy: bool,
            has_unsaved_editors: bool,
        }
        let snapshots: Vec<SiblingSnapshot> = run
            .contestants
            .iter()
            .map(|c| {
                let wt = all_worktrees.iter().find(|w| w.path == c.worktree_path).cloned();
                let nested: Vec<String> = all_worktrees
                    .iter()
                    .filter(|other| holds(&c.worktree_path, &other.path))
                    .map(|other| other.name.clone())
                    .collect();
                let busy = self.is_worktree_agent_busy(&c.worktree_path);
                let unsaved = self.has_unsaved_editors_in_worktree(&c.worktree_path, cx);
                SiblingSnapshot {
                    worktree: wt,
                    path: c.worktree_path.clone(),
                    name: c.worktree_name.clone(),
                    expected_identity: c.worktree_identity.clone(),
                    holds_nested: nested,
                    agent_busy: busy,
                    has_unsaved_editors: unsaved,
                }
            })
            .collect();

        let paths = self.paths.clone();
        let kept_name_bg = kept_name.clone();
        cx.spawn_in(window, async move |this, cx| {
            let prepared = cx
                .background_executor()
                .spawn(async move {
                    // Verify the chosen winner itself still exists and has not been replaced.
                    let winner_ok = snapshots.iter().find(|s| s.path == kept_worktree_path).is_some_and(
                        |winner| {
                            let path = Path::new(&winner.path);
                            winner.worktree.is_some()
                                && path.exists()
                                && winner.expected_identity.as_ref().is_none_or(|id| id.matches(path))
                        },
                    );
                    if !winner_ok {
                        return Err(format!(
                            "Cannot keep {kept_name_bg}: its worktree is missing or was replaced."
                        ));
                    }

                    let updated_runs = FanOutStore::update_locked(&paths, |store| {
                        store.mark_kept(&run_id, &kept_worktree_path);
                    })
                    .ok()
                    .map(|s| s.runs);

                    let targets = manager.lock().sidebar_targets();
                    let mut inputs = Vec::with_capacity(snapshots.len());
                    let mut wt_map: HashMap<String, (Worktree, Option<WorktreeIdentity>)> =
                        HashMap::new();
                    for snap in snapshots {
                        let path = Path::new(&snap.path);
                        let exists = snap.worktree.is_some() && path.exists();
                        let identity_matches = exists
                            && snap.expected_identity.as_ref().is_none_or(|id| id.matches(path));
                        let is_default =
                            snap.worktree.as_ref().is_some_and(|w| w.name == "default");
                        let has_uncommitted = if exists && identity_matches {
                            targets
                                .iter()
                                .find(|t| t.worktree_path == snap.path)
                                .and_then(|t| t.has_uncommitted_changes().ok())
                        } else {
                            Some(false)
                        };
                        if let Some(wt) = snap.worktree {
                            wt_map.insert(snap.path.clone(), (wt, snap.expected_identity));
                        }
                        inputs.push(ContestantCleanupInput {
                            worktree_path: snap.path,
                            worktree_name: snap.name,
                            exists,
                            identity_matches,
                            is_default,
                            holds_nested: snap.holds_nested,
                            agent_busy: snap.agent_busy,
                            has_unsaved_editors: snap.has_unsaved_editors,
                            has_uncommitted,
                        });
                    }
                    let plan = plan_keep_cleanup(&kept_worktree_path, &inputs);
                    Ok((updated_runs, plan, wt_map))
                })
                .await;

            let _ = this.update_in(cx, |this, window, cx| {
                let (updated_runs, plan, wt_map) = match prepared {
                    Ok(ok) => ok,
                    Err(msg) => {
                        this.notice = Some(msg);
                        cx.notify();
                        return;
                    }
                };
                if let Some(runs) = updated_runs {
                    this.fan_out_runs = runs;
                }
                if view_id.is_some()
                    && this.fan_out_view.as_ref().map(|v| v.entity_id()) != view_id
                {
                    cx.notify();
                    return;
                }
                let mut blocked_messages: Vec<String> = plan
                    .blocked()
                    .into_iter()
                    .map(|(item, reason)| format!("{} ({reason})", item.worktree_name))
                    .collect();

                let mut queue: Vec<KeepDeleteCandidate> = Vec::new();
                for item in plan.eligible() {
                    if this.is_worktree_agent_busy(&item.worktree_path) {
                        blocked_messages.push(format!(
                            "{} (Agent is still running or busy. Wait for it to finish or stop it first.)",
                            item.worktree_name
                        ));
                        continue;
                    }
                    if this.has_unsaved_editors_in_worktree(&item.worktree_path, cx) {
                        blocked_messages.push(format!(
                            "{} (Worktree has unsaved editor changes. Save or close them first.)",
                            item.worktree_name
                        ));
                        continue;
                    }
                    if let Some((worktree, expected_identity)) =
                        wt_map.get(&item.worktree_path).cloned()
                        && matches!(item.disposition, CleanupDisposition::Eligible { .. })
                    {
                        queue.push(KeepDeleteCandidate { worktree, expected_identity });
                    }
                }

                if !blocked_messages.is_empty() {
                    this.notice =
                        Some(format!("Kept {kept_name}. Skipped: {}", blocked_messages.join("; ")));
                } else if queue.is_empty() {
                    this.notice = Some(format!(
                        "Kept {kept_name}. No other contestant worktrees remain to delete."
                    ));
                }

                if !queue.is_empty() && this.dialog.is_none() {
                    this.advance_keep_queue(queue, window, cx);
                } else {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Re-sample the next eligible sibling worktree off-thread and open its
    /// Archive/Delete confirmation dialog, skipping any that vanished, were
    /// replaced on disk, became busy, or gained unsaved editors.
    pub(super) fn advance_keep_queue(
        &mut self,
        mut queue: Vec<KeepDeleteCandidate>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(manager) = self.manager.clone() else {
            return;
        };
        let view_id = self.fan_out_view.as_ref().map(|v| v.entity_id());

        while !queue.is_empty() {
            let next = queue.remove(0);
            let still_present =
                self.worktrees.values().flatten().any(|wt| wt.path == next.worktree.path);
            if !still_present {
                continue;
            }
            if self.is_worktree_agent_busy(&next.worktree.path) {
                self.notice =
                    Some(format!("Skipped {}: its agent is running or busy.", next.worktree.name));
                continue;
            }
            if self.has_unsaved_editors_in_worktree(&next.worktree.path, cx) {
                self.notice =
                    Some(format!("Skipped {}: it has unsaved editor changes.", next.worktree.name));
                continue;
            }
            let holds_nested = self
                .worktrees
                .values()
                .flatten()
                .any(|other| holds(&next.worktree.path, &other.path));
            if holds_nested {
                self.notice =
                    Some(format!("Skipped {}: it holds other worktrees.", next.worktree.name));
                continue;
            }

            let next_path = next.worktree.path.clone();
            let expected_identity = next.expected_identity.clone();
            cx.spawn_in(window, async move |this, cx| {
                let (still_matches, has_uncommitted) = cx
                    .background_executor()
                    .spawn(async move {
                        let path = Path::new(&next_path);
                        let matches = path.exists()
                            && expected_identity.as_ref().is_none_or(|id| id.matches(path));
                        if !matches {
                            return (false, Some(false));
                        }
                        let targets = manager.lock().sidebar_targets();
                        let dirty = targets
                            .iter()
                            .find(|t| t.worktree_path == next_path)
                            .and_then(|t| t.has_uncommitted_changes().ok());
                        (true, dirty)
                    })
                    .await;

                let _ = this.update_in(cx, |this, window, cx| {
                    if view_id.is_some()
                        && this.fan_out_view.as_ref().map(|v| v.entity_id()) != view_id
                    {
                        return;
                    }
                    if this.dialog.is_some() {
                        return;
                    }
                    let present =
                        this.worktrees.values().flatten().any(|wt| wt.path == next.worktree.path);
                    if !present || !still_matches {
                        this.notice = Some(format!(
                            "Skipped {}: its worktree is missing or was replaced.",
                            next.worktree.name
                        ));
                        this.advance_keep_queue(queue, window, cx);
                        return;
                    }
                    if this.is_worktree_agent_busy(&next.worktree.path) {
                        this.notice = Some(format!(
                            "Skipped {}: its agent is running or busy.",
                            next.worktree.name
                        ));
                        this.advance_keep_queue(queue, window, cx);
                        return;
                    }
                    if this.has_unsaved_editors_in_worktree(&next.worktree.path, cx) {
                        this.notice = Some(format!(
                            "Skipped {}: it has unsaved editor changes.",
                            next.worktree.name
                        ));
                        this.advance_keep_queue(queue, window, cx);
                        return;
                    }
                    let dirty_warning = keep_dirty_warning(has_uncommitted);
                    this.open_delete_worktree_for_keep(
                        next.worktree,
                        dirty_warning,
                        next.expected_identity,
                        queue,
                        window,
                        cx,
                    );
                });
            })
            .detach();
            return;
        }
        cx.notify();
    }

    /// Minimal sidebar badge for a worktree belonging to a fan-out run.
    /// Kept as a single self-contained helper so `app_view.rs`'s sidebar row
    /// diff stays minimal alongside PR #39.
    pub(super) fn render_sidebar_run_badge(
        &self,
        worktree_path: &str,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let run = self
            .fan_out_runs
            .iter()
            .find(|r| r.contestants.iter().any(|c| c.worktree_path == worktree_path))?;
        let run_id = run.id.clone();
        let label = format!("run: {}", run.name);
        Some(
            div()
                .id(SharedString::from(format!("sidebar-run-badge-{}", worktree_path)))
                .mt_0p5()
                .h(px(16.))
                .px_1p5()
                .rounded_sm()
                .bg(theme::blue().opacity(0.14))
                .text_size(px(10.))
                .text_color(theme::blue())
                .flex()
                .items_center()
                .gap_1()
                .self_start()
                .max_w_full()
                .cursor_pointer()
                .hover(|s| s.bg(theme::blue().opacity(0.24)))
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.open_fan_out_view(Some(run_id.clone()), window, cx);
                }))
                .child(Icon::new(IconName::Columns2).with_size(px(9.)))
                .child(div().truncate().child(label))
                .into_any_element(),
        )
    }

    /// Check whether a worktree belongs to any fan-out run (for the toolbar jump pill).
    pub(super) fn fan_out_run_for_worktree(&self, worktree_path: &str) -> Option<(String, String)> {
        self.fan_out_runs
            .iter()
            .find(|r| r.contestants.iter().any(|c| c.worktree_path == worktree_path))
            .map(|r| (r.id.clone(), r.name.clone()))
    }

    /// Helper for `Dialog::Archive` vcs type lookup (kept local to fan-out flow).
    pub(super) fn vcs_type_for_repo_path(&self, repo_path: &str) -> VcsType {
        self.repos
            .iter()
            .find(|repo| repo.path == repo_path)
            .map(|repo| repo.vcs_type)
            .unwrap_or(VcsType::Git)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use gpui_kit::{Focusable as _, TestAppContext};
    use tempest_core::fan_out::{FanOutStore, MAX_CONTESTANTS, MIN_CONTESTANTS};
    use tempest_core::types::AgentKind;

    use super::super::agents::Hosted;
    use super::super::dialogs::{ArchiveBranchState, Dialog, DialogState};
    use super::super::test_support::{app_on_repo, eventually};
    use crate::fan_out_view::ContestantStatus;

    fn git_head(dir: &str) -> String {
        let out = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    #[gpui_kit::test]
    fn fan_out_dialog_defaults_enforces_caps_and_starts_run(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        // Point worktreeRoot inside the scratch directory and set a prepare script.
        let repo_path = view.read_with(cx, |app, _| app.repos[0].path.clone());
        let manager = view.read_with(cx, |app, _| app.manager.clone().unwrap());
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            cfg.max_concurrent_agents = Some(4);
            mgr.save_config(cfg).unwrap();
            let mut settings = mgr.repo_settings(&repo_path);
            settings.prepare_script = "echo ok > .prepared".to_owned();
            mgr.save_repo_settings(&repo_path, &settings).unwrap();
        }
        view.update(cx, |app, _| {
            app.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
            app.config.max_concurrent_agents = Some(4);
        });

        // Open dialog via command palette command.
        view.update_in(cx, |app, window, cx| app.run_command("fan-out.start", window, cx));
        view.read_with(cx, |app, _| {
            let Some(DialogState { dialog: Dialog::FanOut { contestants, .. }, .. }) = &app.dialog
            else {
                panic!("expected Dialog::FanOut");
            };
            assert_eq!(contestants.len(), MIN_CONTESTANTS, "defaults to 2 contestants");
        });

        // Cannot remove below 2; can add up to 5; 6th is refused.
        view.update(cx, |app, cx| app.fan_out_remove_contestant(0, cx));
        view.read_with(cx, |app, _| {
            let Some(DialogState { dialog: Dialog::FanOut { contestants, .. }, .. }) = &app.dialog
            else {
                unreachable!()
            };
            assert_eq!(contestants.len(), MIN_CONTESTANTS);
        });
        for _ in 0..5 {
            view.update_in(cx, |app, window, cx| app.fan_out_add_contestant(window, cx));
        }
        view.read_with(cx, |app, _| {
            let Some(DialogState { dialog: Dialog::FanOut { contestants, .. }, .. }) = &app.dialog
            else {
                unreachable!()
            };
            assert_eq!(contestants.len(), MAX_CONTESTANTS, "capped at 5 contestants");
        });

        // Empty prompt fails validation.
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        view.read_with(cx, |app, _| {
            let err = app.dialog.as_ref().and_then(|s| s.error.clone()).unwrap_or_default();
            assert!(err.contains("Prompt"), "unexpected error: {err}");
        });

        // 5 contestants exceeds global cap of 4.
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, .. }, .. }) = &app.dialog {
                prompt.update(cx, |p, cx| p.set_value("Compare implementations", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        view.read_with(cx, |app, _| {
            let err = app.dialog.as_ref().and_then(|s| s.error.clone()).unwrap_or_default();
            assert!(err.contains("global limit"), "expected cap error, got: {err}");
        });

        // Trim back to 2 contestants (both Claude with different models) and submit.
        for _ in 0..3 {
            view.update(cx, |app, cx| app.fan_out_remove_contestant(2, cx));
        }
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState { dialog: Dialog::FanOut { name, contestants, .. }, .. }) =
                &mut app.dialog
            {
                name.update(cx, |n, cx| n.set_value("refactor-auth", window, cx));
                contestants[0].agent = AgentKind::Claude;
                contestants[0].model.update(cx, |m, cx| m.set_value("opus", window, cx));
                contestants[0].effort.update(cx, |e, cx| e.set_value("high", window, cx));
                contestants[1].agent = AgentKind::Claude;
                contestants[1].model.update(cx, |m, cx| m.set_value("sonnet", window, cx));
            }
            app.submit_dialog(window, cx);
        });

        eventually(cx, "fan-out run completes and opens Compare view", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none() && app.fan_out_view.is_some())
        });

        let main_sha = git_head(&scratch.worktree);
        view.read_with(cx, |app, cx| {
            assert_eq!(app.fan_out_runs.len(), 1);
            let run = &app.fan_out_runs[0];
            assert_eq!(run.name, "refactor-auth");
            assert_eq!(run.base_commit, main_sha);
            assert_eq!(run.contestants.len(), 2);
            for c in &run.contestants {
                assert!(Path::new(&c.worktree_path).is_dir());
                assert!(Path::new(&c.worktree_path).join(".prepared").is_file());
                assert_eq!(git_head(&c.worktree_path), main_sha);
                assert!(app.trees.contains_key(&c.worktree_path));
            }
            let fv = app.fan_out_view.as_ref().unwrap().read(cx);
            assert_eq!(fv.run_count(), 1);
            assert_eq!(fv.selected_run_id(), Some(run.id.as_str()));
        });

        // Persisted on disk in fan-out-runs.json.
        let reloaded = FanOutStore::load(&tempest_core::config::Paths::new(&scratch.config));
        assert_eq!(reloaded.runs.len(), 1);
    }

    #[gpui_kit::test]
    fn fan_out_compare_view_shows_status_diffs_and_navigates(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        let manager = view.read_with(cx, |app, _| app.manager.clone().unwrap());
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            mgr.save_config(cfg).unwrap();
        }
        view.update(cx, |app, _| {
            app.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
        });

        // Start a 2-contestant run.
        view.update_in(cx, |app, window, cx| {
            app.run_command("fan-out.start", window, cx);
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, name, .. }, .. }) =
                &app.dialog
            {
                prompt.update(cx, |p, cx| p.set_value("Update notes", window, cx));
                name.update(cx, |n, cx| n.set_value("notes-run", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "compare view opened", |cx| {
            view.read_with(cx, |app, _| app.fan_out_view.is_some() && !app.fan_out_runs.is_empty())
        });

        let (wt0, wt1, agent0, agent1) = view.read_with(cx, |app, _| {
            let run = &app.fan_out_runs[0];
            (
                run.contestants[0].worktree_path.clone(),
                run.contestants[1].worktree_path.clone(),
                run.contestants[0].agent_id.clone().unwrap(),
                run.contestants[1].agent_id.clone().unwrap(),
            )
        });

        // Edit notes.txt in wt0 so diff stats against base are non-zero.
        std::fs::write(Path::new(&wt0).join("notes.txt"), "one\ntwo\nthree\nfour\n").unwrap();

        // Simulate live hosted states: contestant 0 Working, contestant 1 Done (turn 1 unseen).
        view.update(cx, |app, cx| {
            app.hosted.insert(
                agent0.clone(),
                Hosted {
                    address: "t1".into(),
                    worktree: wt0.clone(),
                    kind: "claude".into(),
                    state: Some("working".into()),
                    labelled_at: 0,
                    turn: 0,
                    seen_turn: 0,
                    session: None,
                },
            );
            app.hosted.insert(
                agent1.clone(),
                Hosted {
                    address: "t2".into(),
                    worktree: wt1.clone(),
                    kind: "codex".into(),
                    state: Some("idle".into()),
                    labelled_at: 0,
                    turn: 1,
                    seen_turn: 0,
                    session: None,
                },
            );
            if let Some(fv) = app.fan_out_view.clone() {
                fv.update(cx, |v, cx| v.refresh(cx));
            }
            cx.notify();
        });

        eventually(cx, "diff stats loaded for contestants", |cx| {
            view.read_with(cx, |app, cx| {
                let fv = app.fan_out_view.as_ref().unwrap().read(cx);
                fv.metrics_loaded_count() == 2 && fv.stats_for(&wt0).is_some()
            })
        });

        view.read_with(cx, |app, cx| {
            let fv = app.fan_out_view.as_ref().unwrap().read(cx);
            let stats = fv.stats_for(&wt0).unwrap();
            assert_eq!(stats.additions, 2);
            assert_eq!(stats.files_changed, 1);
            assert_eq!(fv.live_status_for(&wt0).unwrap().status, ContestantStatus::Working);
            assert_eq!(fv.live_status_for(&wt1).unwrap().status, ContestantStatus::Done);
        });

        // Cmd+W closes the Compare view without closing tabs behind it.
        view.update_in(cx, |app, window, cx| app.run_command("close-tab", window, cx));
        assert!(view.read_with(cx, |app, _| app.fan_out_view.is_none()));

        // Open Diff navigates to contestant 0's Git view in SinceTrunk scope.
        view.update_in(cx, |app, window, cx| {
            app.open_fan_out_view(None, window, cx);
            app.open_contestant_diff(&wt0, window, cx);
        });
        view.read_with(cx, |app, _| {
            assert!(app.fan_out_view.is_none());
            assert_eq!(app.selected.as_deref(), Some(wt0.as_str()));
            assert!(app.vcs_mode.contains(&wt0));
        });

        // Go to Agent exits VCS mode and focuses contestant 1's agent tab.
        view.update_in(cx, |app, window, cx| {
            app.open_fan_out_view(None, window, cx);
            app.go_to_contestant_agent(&wt1, Some(agent1.clone()), window, cx);
        });
        view.read_with(cx, |app, _| {
            assert!(app.fan_out_view.is_none());
            assert_eq!(app.selected.as_deref(), Some(wt1.as_str()));
            assert!(!app.vcs_mode.contains(&wt1));
            let selected_tab = app.current_pane().and_then(|p| p.selected_tab());
            assert_eq!(selected_tab.and_then(|t| t.terminal_id.as_deref()), Some(agent1.as_str()));
        });

        // Open PR opens the existing OpenPr dialog on the contestant's worktree.
        view.update_in(cx, |app, window, cx| {
            app.open_fan_out_view(None, window, cx);
            app.open_contestant_pr(&wt1, window, cx);
        });
        view.read_with(cx, |app, _| {
            assert!(matches!(
                &app.dialog,
                Some(DialogState { dialog: Dialog::OpenPr { worktree, .. }, .. })
                if worktree.path == wt1
            ));
        });
    }

    #[gpui_kit::test]
    fn fan_out_keep_this_one_protects_busy_and_requires_dirty_confirmation(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        let manager = view.read_with(cx, |app, _| app.manager.clone().unwrap());
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            mgr.save_config(cfg).unwrap();
        }
        view.update(cx, |app, _| {
            app.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
        });

        // Create a 3-contestant run.
        view.update_in(cx, |app, window, cx| {
            app.run_command("fan-out.start", window, cx);
            app.fan_out_add_contestant(window, cx);
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, name, .. }, .. }) =
                &app.dialog
            {
                prompt.update(cx, |p, cx| p.set_value("Three-way test", window, cx));
                name.update(cx, |n, cx| n.set_value("keep-test", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "3-contestant run created", |cx| {
            view.read_with(cx, |app, _| {
                app.fan_out_runs.first().is_some_and(|r| r.contestants.len() == 3)
            })
        });

        let (run_id, winner, dirty_wt, busy_wt, busy_agent) = view.read_with(cx, |app, _| {
            let run = &app.fan_out_runs[0];
            (
                run.id.clone(),
                run.contestants[0].worktree_path.clone(),
                run.contestants[1].worktree_path.clone(),
                run.contestants[2].worktree_path.clone(),
                run.contestants[2].agent_id.clone().unwrap(),
            )
        });

        // Make contestant 1 dirty (uncommitted file), and contestant 2 busy (Working).
        std::fs::write(Path::new(&dirty_wt).join("wip.txt"), "uncommitted\n").unwrap();
        view.update(cx, |app, _| {
            app.hosted.insert(
                busy_agent,
                Hosted {
                    address: "t-busy".into(),
                    worktree: busy_wt.clone(),
                    kind: "antigravity".into(),
                    state: Some("working".into()),
                    labelled_at: 0,
                    turn: 0,
                    seen_turn: 0,
                    session: None,
                },
            );
        });

        // Click "Keep this one" on winner.
        view.update_in(cx, |app, window, cx| {
            app.keep_contestant(run_id.clone(), winner.clone(), window, cx);
        });

        // Busy contestant is skipped with a notice; dirty contestant opens Archive dialog
        // requiring explicit dirty confirmation.
        eventually(cx, "archive confirmation opened for dirty contestant", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            worktree,
                            branch: ArchiveBranchState::Ready(_),
                            dirty_warning: Some(_),
                            dirty_confirmed: false,
                            ..
                        },
                        ..
                    }) if worktree.path == dirty_wt
                )
            })
        });

        view.read_with(cx, |app, _| {
            let notice = app.notice.clone().unwrap_or_default();
            assert!(notice.contains("busy"), "busy contestant must be reported: {notice}");
        });

        // Submitting without confirming dirty checkbox is refused!
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        view.read_with(cx, |app, _| {
            assert!(app.dialog.is_some(), "dialog stays open until dirty work is confirmed");
            assert!(Path::new(&dirty_wt).exists(), "dirty worktree must NOT be deleted");
        });

        // Confirm dirty checkbox, then submit -> deletes dirty_wt, keeps winner & busy_wt!
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState { dialog: Dialog::Archive { dirty_confirmed, .. }, .. }) =
                &mut app.dialog
            {
                *dirty_confirmed = true;
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "dirty contestant deleted after confirmation", |cx| {
            view.read_with(cx, |app, _| {
                app.dialog.is_none()
                    && !app.worktrees.values().flatten().any(|w| w.path == dirty_wt)
            })
        });
        assert!(!Path::new(&dirty_wt).exists(), "confirmed worktree removed");
        assert!(Path::new(&winner).exists(), "kept contestant preserved");
        assert!(Path::new(&busy_wt).exists(), "busy contestant never deleted");
    }

    #[gpui_kit::test]
    fn fan_out_is_refused_on_ssh_host_folders(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update(cx, |app, _| {
            app.selected = Some("ssh://buildbox/srv/project".into());
        });
        view.update_in(cx, |app, window, cx| app.run_command("fan-out.start", window, cx));
        view.read_with(cx, |app, _| {
            assert!(app.dialog.is_none(), "dialog must not open on an SSH host folder");
            let notice = app.notice.clone().unwrap_or_default();
            assert!(!notice.is_empty(), "a clear notice must be shown");
        });
    }

    #[gpui_kit::test]
    fn fan_out_keep_blocks_busy_after_open_and_hookless_agent(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        let manager = view.read_with(cx, |app, _| app.manager.clone().unwrap());
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            mgr.save_config(cfg).unwrap();
        }
        view.update(cx, |app, _| {
            app.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
        });

        // Create a clean 2-contestant run.
        view.update_in(cx, |app, window, cx| {
            app.run_command("fan-out.start", window, cx);
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, name, .. }, .. }) =
                &app.dialog
            {
                prompt.update(cx, |p, cx| p.set_value("Two-way clean", window, cx));
                name.update(cx, |n, cx| n.set_value("busy-race", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "2-contestant run created", |cx| {
            view.read_with(cx, |app, _| {
                app.fan_out_runs.first().is_some_and(|r| r.contestants.len() == 2)
            })
        });
        let (run_id, winner, sibling, sibling_agent) = view.read_with(cx, |app, _| {
            let run = &app.fan_out_runs[0];
            (
                run.id.clone(),
                run.contestants[0].worktree_path.clone(),
                run.contestants[1].worktree_path.clone(),
                run.contestants[1].agent_id.clone().unwrap(),
            )
        });

        // 1) A live hookless agent (`state: None`, e.g. Pi) is blocked by Keep.
        view.update(cx, |app, _| {
            app.hosted.insert(
                sibling_agent.clone(),
                Hosted {
                    address: "t-pi".into(),
                    worktree: sibling.clone(),
                    kind: "pi".into(),
                    state: None,
                    labelled_at: 0,
                    turn: 0,
                    seen_turn: 0,
                    session: None,
                },
            );
        });
        view.update_in(cx, |app, window, cx| {
            app.keep_contestant(run_id.clone(), winner.clone(), window, cx);
        });
        eventually(cx, "hookless live agent blocked", |cx| {
            view.read_with(cx, |app, _| {
                app.notice.as_deref().is_some_and(|n| n.contains("Skipped"))
            })
        });
        view.read_with(cx, |app, _| {
            assert!(app.dialog.is_none(), "hookless live agent must not open delete dialog");
        });
        assert!(Path::new(&sibling).exists());

        // 2) Clear hosted entry so sibling is clean and idle -> Delete dialog opens
        //    with `dirty_warning: None` and empty `keep_queue` (the exact 2-agent clean case).
        view.update_in(cx, |app, window, cx| {
            app.hosted.clear();
            app.notice = None;
            app.keep_contestant(run_id.clone(), winner.clone(), window, cx);
        });
        eventually(cx, "clean delete dialog opened", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            worktree,
                            branch: ArchiveBranchState::Ready(_),
                            from_keep: true,
                            dirty_warning: None,
                            ..
                        },
                        ..
                    }) if worktree.path == sibling
                )
            })
        });

        // Agent starts working AFTER the dialog opened -> submit must REFUSE!
        view.update_in(cx, |app, window, cx| {
            app.hosted.insert(
                sibling_agent.clone(),
                Hosted {
                    address: "t-working".into(),
                    worktree: sibling.clone(),
                    kind: "codex".into(),
                    state: Some("working".into()),
                    labelled_at: 0,
                    turn: 0,
                    seen_turn: 0,
                    session: None,
                },
            );
            app.submit_dialog(window, cx);
        });
        view.read_with(cx, |app, _| {
            assert!(app.dialog.is_some(), "dialog stays open when agent became busy");
            let err = app.dialog.as_ref().and_then(|s| s.error.as_deref()).unwrap_or("");
            assert!(err.contains("running or busy"), "unexpected error: {err}");
        });
        assert!(Path::new(&sibling).exists(), "busy sibling must NOT be deleted");
    }

    #[gpui_kit::test]
    fn fan_out_keep_blocks_unsaved_editor_and_preserves_it(cx: &mut TestAppContext) {
        use tempest_core::pane::EditorType;

        let (scratch, view, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        let manager = view.read_with(cx, |app, _| app.manager.clone().unwrap());
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            mgr.save_config(cfg).unwrap();
        }
        view.update(cx, |app, _| {
            app.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
        });

        view.update_in(cx, |app, window, cx| {
            app.run_command("fan-out.start", window, cx);
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, name, .. }, .. }) =
                &app.dialog
            {
                prompt.update(cx, |p, cx| p.set_value("Editor test", window, cx));
                name.update(cx, |n, cx| n.set_value("unsaved-test", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "run created", |cx| {
            view.read_with(cx, |app, _| {
                app.fan_out_runs.first().is_some_and(|r| r.contestants.len() == 2)
            })
        });
        let (run_id, winner, sibling) = view.read_with(cx, |app, _| {
            let run = &app.fan_out_runs[0];
            (
                run.id.clone(),
                run.contestants[0].worktree_path.clone(),
                run.contestants[1].worktree_path.clone(),
            )
        });

        // Open `notes.txt` in sibling in the built-in editor and make an unsaved edit.
        let file_path = Path::new(&sibling).join("notes.txt").to_string_lossy().into_owned();
        view.update_in(cx, |app, window, cx| {
            app.select_worktree(&sibling, window, cx);
            app.open_file(&file_path, None, Some(EditorType::BuiltIn), window, cx);
        });
        let tab_id = view.read_with(cx, |app, _| {
            app.trees[&sibling]
                .all_panes()
                .into_iter()
                .flat_map(|p| p.tabs.iter())
                .find(|t| t.editor_file_path.as_deref() == Some(file_path.as_str()))
                .unwrap()
                .id
                .clone()
        });
        eventually(cx, "editor loaded", |cx| {
            view.read_with(cx, |app, cx| {
                app.editors.get(&tab_id).is_some_and(|ed| !ed.read(cx).text(cx).is_empty())
            })
        });
        let editor = view.read_with(cx, |app, _| app.editors.get(&tab_id).unwrap().clone());
        editor.update_in(cx, |ed, window, cx| ed.focus(window, cx));
        cx.run_until_parked();
        cx.simulate_input("unsaved ");
        cx.run_until_parked();
        assert!(editor.read_with(cx, |ed, _| ed.is_dirty()));

        // Open Compare view and click Keep on winner: sibling must be blocked,
        // NOT deleted, and its unsaved editor buffer must remain intact!
        view.update_in(cx, |app, window, cx| {
            app.open_fan_out_view(Some(run_id.clone()), window, cx);
            app.keep_contestant(run_id.clone(), winner.clone(), window, cx);
        });
        eventually(cx, "unsaved editor blocked notice", |cx| {
            view.read_with(cx, |app, _| {
                app.notice.as_deref().is_some_and(|n| n.contains("unsaved editor"))
            })
        });
        view.read_with(cx, |app, cx| {
            assert!(app.dialog.is_none());
            assert!(app.editors.get(&tab_id).is_some_and(|ed| ed.read(cx).is_dirty()));
        });
        assert!(Path::new(&sibling).exists());
    }

    #[gpui_kit::test]
    fn fan_out_keep_refuses_newly_dirty_worktree_and_switches_to_dirty_confirmation(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        let manager = view.read_with(cx, |app, _| app.manager.clone().unwrap());
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            mgr.save_config(cfg).unwrap();
        }
        view.update(cx, |app, _| {
            app.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
        });

        view.update_in(cx, |app, window, cx| {
            app.run_command("fan-out.start", window, cx);
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, name, .. }, .. }) =
                &app.dialog
            {
                prompt.update(cx, |p, cx| p.set_value("Dirty TOCTOU", window, cx));
                name.update(cx, |n, cx| n.set_value("toctou-run", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "run created", |cx| {
            view.read_with(cx, |app, _| {
                app.fan_out_runs.first().is_some_and(|r| r.contestants.len() == 2)
            })
        });
        let (run_id, winner, sibling) = view.read_with(cx, |app, _| {
            let run = &app.fan_out_runs[0];
            (
                run.id.clone(),
                run.contestants[0].worktree_path.clone(),
                run.contestants[1].worktree_path.clone(),
            )
        });

        // Open Keep delete dialog while sibling is CLEAN.
        view.update_in(cx, |app, window, cx| {
            app.keep_contestant(run_id.clone(), winner.clone(), window, cx);
        });
        eventually(cx, "clean delete dialog opened", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            worktree,
                            branch: ArchiveBranchState::Ready(_),
                            dirty_warning: None,
                            ..
                        },
                        ..
                    }) if worktree.path == sibling
                )
            })
        });

        // Write an untracked file AFTER the dialog opened!
        let new_file = Path::new(&sibling).join("last-second.txt");
        std::fs::write(&new_file, "important work\n").unwrap();

        // Submitting clean delete MUST fail and switch the open dialog to explicit dirty confirmation!
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "dialog switches to explicit dirty confirmation", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        busy: false,
                        dialog: Dialog::Archive {
                            dirty_warning: Some(_),
                            dirty_confirmed: false,
                            ..
                        },
                        ..
                    })
                )
            })
        });
        assert!(new_file.is_file(), "newly dirty worktree must NOT be removed unconfirmed");
        view.read_with(cx, |app, _| {
            assert!(app.trees.contains_key(&sibling), "tabs preserved when clean delete refused");
        });

        // After explicitly checking the dirty checkbox, deletion succeeds.
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState { dialog: Dialog::Archive { dirty_confirmed, .. }, .. }) =
                &mut app.dialog
            {
                *dirty_confirmed = true;
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "confirmed dirty sibling deleted", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none() && !Path::new(&sibling).exists())
        });
    }

    #[gpui_kit::test]
    fn fan_out_keep_ignores_reused_worktree_path(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        let manager = view.read_with(cx, |app, _| app.manager.clone().unwrap());
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            mgr.save_config(cfg).unwrap();
        }
        view.update(cx, |app, _| {
            app.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
        });

        view.update_in(cx, |app, window, cx| {
            app.run_command("fan-out.start", window, cx);
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, name, .. }, .. }) =
                &app.dialog
            {
                prompt.update(cx, |p, cx| p.set_value("Identity test", window, cx));
                name.update(cx, |n, cx| n.set_value("reuse-run", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "run created", |cx| {
            view.read_with(cx, |app, _| {
                app.fan_out_runs.first().is_some_and(|r| r.contestants.len() == 2)
            })
        });
        let (repo_id, run_id, winner, sibling_id, sibling_name, sibling_path) =
            view.read_with(cx, |app, _| {
                let run = &app.fan_out_runs[0];
                (
                    run.repo_id.clone(),
                    run.id.clone(),
                    run.contestants[0].worktree_path.clone(),
                    run.contestants[1].worktree_id.clone(),
                    run.contestants[1].worktree_name.clone(),
                    run.contestants[1].worktree_path.clone(),
                )
            });

        // Archive sibling and immediately create a brand-new unrelated worktree at the same path!
        {
            let mut mgr = manager.lock();
            mgr.archive_worktree_deleting_branch(&sibling_id, None).unwrap();
            let replacement = mgr
                .create_worktree(&repo_id, &sibling_name, Some("unrelated-work"), false)
                .unwrap();
            assert_eq!(replacement.worktree.path, sibling_path);
            let refreshed = mgr.worktrees(&repo_id);
            view.update(cx, |app, _| {
                app.worktrees.insert(repo_id.clone(), refreshed);
            });
        }

        // Click Keep on winner in the old run -> replacement worktree has a new
        // filesystem identity so Keep must treat the old contestant as already
        // gone and NOT offer to delete the replacement!
        view.update_in(cx, |app, window, cx| {
            app.keep_contestant(run_id.clone(), winner.clone(), window, cx);
        });
        eventually(cx, "keep completed with no sibling delete dialog", |cx| {
            view.read_with(cx, |app, _| {
                app.notice.as_deref().is_some_and(|n| n.contains("No other contestant"))
            })
        });
        view.read_with(cx, |app, _| {
            assert!(app.dialog.is_none());
        });
        assert!(Path::new(&sibling_path).exists(), "replacement worktree must remain untouched");
    }

    #[gpui_kit::test]
    fn fan_out_refuses_live_no_daemon_mode_before_creating_worktrees(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktrees_root = scratch.config.join("wt-root");
        let manager = view.read_with(cx, |app, _| app.manager.clone().unwrap());
        {
            let mut mgr = manager.lock();
            let mut cfg = mgr.config().clone();
            cfg.worktree_root = worktrees_root.to_string_lossy().into_owned();
            mgr.save_config(cfg).unwrap();
        }
        view.update(cx, |app, _| {
            app.config.worktree_root = worktrees_root.to_string_lossy().into_owned();
            app.live = true;
            app.host = None;
        });

        let before = view.read_with(cx, |app, _| app.worktrees.values().flatten().count());
        view.update_in(cx, |app, window, cx| {
            app.run_command("fan-out.start", window, cx);
            if let Some(DialogState { dialog: Dialog::FanOut { prompt, .. }, .. }) = &app.dialog {
                prompt.update(cx, |p, cx| p.set_value("Should be refused", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        view.read_with(cx, |app, _| {
            let err = app.dialog.as_ref().and_then(|s| s.error.as_deref()).unwrap_or("");
            assert!(err.contains("herdr-core"), "expected herdr-core error, got: {err}");
            assert_eq!(app.worktrees.values().flatten().count(), before);
            assert!(app.fan_out_runs.is_empty());
        });
    }

    #[gpui_kit::test]
    fn fan_out_dialog_keyboard_focus_and_return_handling(cx: &mut TestAppContext) {
        use gpui_kit::{KeyDownEvent, KeyUpEvent, Keystroke};

        use super::super::dialogs::FanOutBaseChoice;

        let press_key = |cx: &mut gpui_kit::VisualTestContext, key: &'static str| {
            let keystroke = Keystroke::parse(key).unwrap();
            cx.simulate_event(KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: false,
                prefer_character_input: false,
            });
            cx.simulate_event(KeyUpEvent { keystroke });
            cx.run_until_parked();
        };

        let (_scratch, view, cx) = app_on_repo(cx);
        view.update_in(cx, |app, window, cx| app.run_command("fan-out.start", window, cx));
        cx.run_until_parked();

        // Opening Dialog::FanOut focuses the Prompt textarea so the user can type immediately.
        cx.update(|window, cx| {
            let Some(DialogState { dialog: Dialog::FanOut { prompt, .. }, .. }) =
                &view.read(cx).dialog
            else {
                panic!("expected Dialog::FanOut");
            };
            assert!(prompt.read(cx).focus_handle(cx).is_focused(window));
        });

        // Start keyboard Tab traversal from the single-line Run name field.
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState { dialog: Dialog::FanOut { name, .. }, .. }) = &app.dialog {
                name.update(cx, |n, cx| n.focus(window, cx));
            }
        });
        cx.run_until_parked();

        // Tabbing through base buttons (`Trunk`, `Current head`, `Branch / ref`),
        // `Add contestant`, and agent-kind buttons activates them with Enter
        // without prematurely submitting the form!
        let mut switched_base = false;
        let mut added_contestant = false;
        let mut changed_agent_kind = false;
        for _ in 0..16 {
            cx.simulate_keystrokes("tab");
            cx.run_until_parked();
            let in_input = cx.update(|window, cx| {
                let app = view.read(cx);
                let Some(DialogState {
                    focus,
                    dialog: Dialog::FanOut { prompt, name, branch, contestants, .. },
                    ..
                }) = &app.dialog
                else {
                    panic!("dialog closed unexpectedly");
                };
                assert!(focus.contains_focused(window, cx), "Tab must stay trapped inside dialog");
                prompt.read(cx).focus_handle(cx).is_focused(window)
                    || name.read(cx).focus_handle(cx).is_focused(window)
                    || branch.read(cx).focus_handle(cx).is_focused(window)
                    || contestants.iter().any(|row| {
                        row.model.read(cx).focus_handle(cx).is_focused(window)
                            || row.effort.read(cx).focus_handle(cx).is_focused(window)
                    })
            });
            if in_input {
                continue;
            }
            let (before_base, before_count, before_agent0) = view.read_with(cx, |app, _| {
                let Some(DialogState {
                    dialog: Dialog::FanOut { base_choice, contestants, .. },
                    ..
                }) = &app.dialog
                else {
                    unreachable!()
                };
                (*base_choice, contestants.len(), contestants[0].agent)
            });
            press_key(cx, "enter");
            view.read_with(cx, |app, _| {
                let state = app.dialog.as_ref().expect("dialog remains open");
                assert_eq!(
                    state.error, None,
                    "Enter on a focused button must not trigger whole-form submission"
                );
                let Dialog::FanOut { base_choice, contestants, .. } = &state.dialog else {
                    unreachable!()
                };
                if *base_choice != before_base {
                    switched_base = true;
                }
                if contestants.len() > before_count {
                    added_contestant = true;
                }
                if contestants[0].agent != before_agent0 {
                    changed_agent_kind = true;
                }
            });
            if switched_base && added_contestant && changed_agent_kind {
                break;
            }
        }
        assert!(switched_base, "keyboard Enter on base button must change base choice");
        assert!(added_contestant, "keyboard Enter on Add contestant button must add a row");
        assert!(changed_agent_kind, "keyboard Enter on agent-kind button must change agent");
        // Verify base choice was indeed switched away from Trunk.
        view.read_with(cx, |app, _| {
            let Some(DialogState { dialog: Dialog::FanOut { base_choice, .. }, .. }) = &app.dialog
            else {
                unreachable!()
            };
            assert_ne!(*base_choice, FanOutBaseChoice::Trunk);
        });

        // Focusing the single-line Run name input and pressing Enter DOES submit.
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState { dialog: Dialog::FanOut { name, .. }, .. }) = &app.dialog {
                name.update(cx, |n, cx| n.focus(window, cx));
            }
        });
        cx.run_until_parked();
        press_key(cx, "enter");
        view.read_with(cx, |app, _| {
            let err = app.dialog.as_ref().and_then(|s| s.error.as_deref()).unwrap_or("");
            assert!(
                err.contains("Base reference") || err.contains("Prompt"),
                "Enter in single-line field must submit: {err}"
            );
        });
    }
}
