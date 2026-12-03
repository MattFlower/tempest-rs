//! Scheduled Work overlay in `AppView`: opens over the window right of the
//! activity bar (like Code Review and the Worktree Manager), runs schedules
//! off the main thread on "Run Now", and clicks through from run history to
//! the worktree or agent tab.

use std::path::Path;

use gpui_kit::prelude::*;
use gpui_kit::{Context, Window};
use tempest_control::schedule::{NoopNotifier, RunScheduleOptions, ScheduleEnv, run_schedule};
use tempest_control::service::{Caller, Control};
use tempest_control::types::ControlError;
use tempest_core::config::PathResolver;
use tempest_core::schedule::default_scheduler;
use tempest_hc::HcClient;

use super::AppView;
use crate::scheduled_work_view::{ScheduledWorkEvent, ScheduledWorkView};

/// Commands that leave Scheduled Work open: those that do not show anything
/// it covers (the worktree, sidebar, Session panel, or Run pane).
pub(super) fn keeps_scheduled_work(command_id: &str) -> bool {
    matches!(
        command_id,
        "scheduled-work"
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
    pub(super) fn toggle_scheduled_work(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.scheduled_work.is_some() {
            self.close_scheduled_work(window, cx);
        } else {
            self.open_scheduled_work(window, cx);
        }
    }

    pub(super) fn open_scheduled_work(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.scheduled_work.is_some() {
            return;
        }
        self.set_code_review_open(false, window, cx);
        self.worktree_manager = None;

        let paths = self.paths.clone();
        let live = self.live;
        let (repos, worktrees) = (&self.repos, &self.worktrees);
        let view = cx.new(|cx| ScheduledWorkView::new(paths, live, repos, worktrees, cx));
        cx.subscribe_in(
            &view,
            window,
            |this, _, event: &ScheduledWorkEvent, window, cx| match event {
                ScheduledWorkEvent::OpenWorktree(path) => {
                    this.close_scheduled_work(window, cx);
                    this.select_worktree(&path.clone(), window, cx);
                }
                ScheduledWorkEvent::OpenAgent { agent_id, worktree_path } => {
                    this.open_scheduled_agent(agent_id, worktree_path.as_deref(), window, cx);
                }
                ScheduledWorkEvent::RunNow(id) => {
                    this.run_schedule_now(id.clone(), cx);
                }
                ScheduledWorkEvent::Close => this.close_scheduled_work(window, cx),
            },
        )
        .detach();
        self.scheduled_work = Some(view);
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn close_scheduled_work(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.scheduled_work.take().is_some() {
            self.focus_current_tab(window, cx);
            cx.notify();
        }
    }

    pub(super) fn sync_scheduled_work(&mut self, cx: &mut Context<Self>) {
        let Some(view) = self.scheduled_work.clone() else {
            return;
        };
        view.update(cx, |view, cx| view.set_repos(&self.repos, &self.worktrees, cx));
    }

    /// Click-through from run history to the launched agent's tab, falling
    /// back to opening its worktree if the tab is no longer present.
    fn open_scheduled_agent(
        &mut self,
        agent_id: &str,
        worktree_path: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.scheduled_work = None;
        if let Some(path) = worktree_path {
            self.ensure_worktree_tree(path, cx);
        }
        if let Some((path, pane_id, tab_id)) = self.locate_terminal(agent_id) {
            self.reveal_terminal_tab(&path, &pane_id, &tab_id, window, cx);
            return;
        }
        if let Some(path) = worktree_path
            && self.worktrees.values().flatten().any(|w| w.path == path)
        {
            self.select_worktree(path, window, cx);
            return;
        }
        self.focus_current_tab(window, cx);
        cx.notify();
    }

    /// Execute `Run Now` off the main thread against the app's herdr-core session.
    fn run_schedule_now(&mut self, schedule_id: String, cx: &mut Context<Self>) {
        if !self.live {
            if let Some(view) = self.scheduled_work.clone() {
                view.update(cx, |view, cx| {
                    view.set_run_feedback(None, Some("Run Now is disabled in tests.".into()), cx);
                });
            }
            return;
        }
        let paths = self.paths.clone();
        let session = tempest_hc::session_name();
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let backend = default_scheduler();
                    let notifier = NoopNotifier;
                    let exe_dir = std::env::current_exe()
                        .ok()
                        .and_then(|p| p.parent().map(Path::to_path_buf));
                    let tempest_bin =
                        exe_dir.as_ref().map(|d| d.join("tempest")).filter(|p| p.is_file());
                    let hook_bin =
                        exe_dir.as_ref().map(|d| d.join("tempest-hook")).filter(|p| p.is_file());
                    let env = ScheduleEnv {
                        paths: &paths,
                        backend: backend.as_ref(),
                        tempest_binary: tempest_bin.as_deref(),
                        hc_session_override: None,
                        notifier: &notifier,
                        on_host: false,
                        cwd: "",
                    };
                    let mut connect = || {
                        let hc = PathResolver::default().resolve("hc", None).map_err(|_| {
                            ControlError::new(
                                503,
                                "tempest_not_running",
                                "herdr-core (`hc`) is not installed.",
                            )
                        })?;
                        let client = HcClient::connect(&session, &hc).map_err(|err| {
                            ControlError::new(
                                503,
                                "tempest_not_running",
                                format!("Could not reach herdr-core: {err}"),
                            )
                        })?;
                        let mut control = Control::new(client, paths.clone(), Caller::default());
                        control.hook_binary = hook_bin.clone();
                        control.mcp_binary = tempest_bin.clone();
                        control.mcp_hint = tempest_bin.is_some();
                        Ok(control)
                    };
                    run_schedule(&env, &schedule_id, RunScheduleOptions::default(), &mut connect)
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                // Refresh worktrees in case the schedule created a new one.
                if let Some(manager) = this.manager.clone() {
                    let mut guard = manager.lock();
                    for repo in &this.repos {
                        let fresh = guard.refresh_worktrees(&repo.id);
                        this.worktrees.insert(repo.id.clone(), fresh);
                    }
                }
                if let Some(view) = this.scheduled_work.clone() {
                    view.update(cx, |view, cx| match outcome {
                        Ok(res) => {
                            let msg = format!(
                                "{}: {}",
                                res.record.schedule_name,
                                res.record.outcome.label()
                            );
                            view.set_run_feedback(Some(msg), res.record.error, cx);
                        }
                        Err(err) => {
                            view.set_run_feedback(None, Some(err.message), cx);
                        }
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::TestAppContext;
    use serde_json::Map;
    use tempest_core::agents::PermissionMode;
    use tempest_core::pane::PaneTab;
    use tempest_core::schedule::{HistoryStore, RunOutcome, RunRecord, RunTrigger, ScheduleStore};
    use tempest_core::types::PaneTabKind;

    use super::super::test_support::{app_on_repo, eventually};

    #[gpui_kit::test]
    fn scheduled_work_view_creates_toggles_deletes_and_navigates_history(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();

        // Open via command palette command.
        view.update_in(cx, |app, window, cx| app.run_command("scheduled-work", window, cx));
        cx.run_until_parked();
        assert!(
            view.read_with(cx, |app, _| app.scheduled_work.is_some() && app.is_window_covered())
        );

        // Open editor, select Bypass permission mode, verify warning is shown, then save.
        let sw = view.read_with(cx, |app, _| app.scheduled_work.clone().unwrap());
        sw.update_in(cx, |sw, window, cx| {
            sw.open_new_editor(window, cx);
            sw.set_editor_test_fields(
                "Daily Check",
                "Run tests and summarize",
                PermissionMode::Bypass,
                window,
                cx,
            );
            assert!(sw.editor_permission_warning().is_some_and(|w| w.contains("Warning:")));
            sw.save_editor(cx);
        });

        eventually(cx, "schedule saved and listed", |cx| {
            sw.read_with(cx, |sw, _| sw.schedule_count() == 1 && !sw.has_editor())
        });
        let id = sw.read_with(cx, |sw, _| sw.schedule_ids()[0].clone());
        assert_eq!(sw.read_with(cx, |sw, _| sw.schedule_enabled(&id)), Some(true));

        // Toggle paused.
        sw.update(cx, |sw, cx| sw.toggle_enabled(id.clone(), false, cx));
        eventually(cx, "schedule paused", |cx| {
            sw.read_with(cx, |sw, _| sw.schedule_enabled(&id) == Some(false))
        });

        // Verify persisted on disk in scratch config dir (never real config or launchd).
        let paths = view.read_with(cx, |app, _| app.paths.clone());
        let on_disk = ScheduleStore::of(&paths).load();
        assert_eq!(on_disk.schedules.len(), 1);
        assert!(!on_disk.schedules[0].enabled);

        // Seed a history record pointing to an agent tab in the scratch worktree.
        let agent_tab_terminal_id = "sched-agent-tab-1".to_owned();
        view.update_in(cx, |app, window, cx| {
            let pane_id = app.current_pane().unwrap().id.clone();
            let mut tab = PaneTab::new(PaneTabKind::Shell, "Scheduled Run");
            tab.terminal_id = Some(agent_tab_terminal_id.clone());
            app.add_tab(&pane_id, tab, window, cx);
            // Re-open Scheduled Work after add_tab.
            app.open_scheduled_work(window, cx);
        });
        HistoryStore::of(&paths)
            .append(&RunRecord {
                id: "run-1".into(),
                schedule_id: id.clone(),
                schedule_name: "Daily Check".into(),
                started_at: "2026-12-03T09:00:00.000Z".into(),
                scheduled_for: Some("2026-12-03T09:00:00.000Z".into()),
                trigger: RunTrigger::CatchUp,
                outcome: RunOutcome::Launched,
                worktree_path: Some(worktree.clone()),
                agent_id: Some(agent_tab_terminal_id.clone()),
                error: None,
                warning: None,
                unknown: Map::new(),
            })
            .unwrap();

        let sw2 = view.read_with(cx, |app, _| app.scheduled_work.clone().unwrap());
        sw2.update(cx, |sw, cx| sw.refresh(cx));
        eventually(cx, "history loaded", |cx| sw2.read_with(cx, |sw, _| sw.history_count() == 1));

        // Click through to agent tab closes Scheduled Work and selects that tab.
        sw2.update(cx, |sw, cx| sw.trigger_open_run(0, cx));
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(app.scheduled_work.is_none());
            assert_eq!(app.selected.as_deref(), Some(worktree.as_str()));
            let selected_tab = app.current_pane().and_then(|p| p.selected_tab());
            assert_eq!(
                selected_tab.and_then(|t| t.terminal_id.as_deref()),
                Some(agent_tab_terminal_id.as_str())
            );
        });

        // Re-open and delete the schedule.
        view.update_in(cx, |app, window, cx| app.run_command("scheduled-work", window, cx));
        let sw3 = view.read_with(cx, |app, _| app.scheduled_work.clone().unwrap());
        eventually(cx, "schedule reloaded", |cx| {
            sw3.read_with(cx, |sw, _| sw.schedule_count() == 1)
        });
        sw3.update(cx, |sw, cx| sw.delete_schedule(id.clone(), cx));
        eventually(cx, "schedule deleted", |cx| {
            sw3.read_with(cx, |sw, _| sw.schedule_count() == 0)
        });

        // ⌘W (close-tab) closes Scheduled Work without closing tabs behind it.
        view.update_in(cx, |app, window, cx| app.run_command("close-tab", window, cx));
        assert!(view.read_with(cx, |app, _| app.scheduled_work.is_none()));
    }
}
