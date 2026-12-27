//! Scheduled Work overlay in `AppView`: opens over the window right of the
//! activity bar (like PR Review and the Worktree Manager), runs schedules
//! off the main thread on "Run Now", and clicks through from run history to
//! the worktree or agent tab.

use std::path::Path;

use gpui_kit::prelude::*;
use gpui_kit::{Context, WeakEntity, Window};
use tempest_control::schedule::{
    NoopNotifier, RunScheduleOptions, RunScheduleResult, ScheduleEnv, run_schedule,
};
use tempest_control::service::{Caller, Control};
use tempest_control::types::ControlError;
use tempest_core::config::PathResolver;
use tempest_core::schedule::{ScheduleStore, default_scheduler, hc_session_override_from_env};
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
            | "palette.worktrees"
            | "palette.recent-files"
            | "find-in-files"
            | "replace-in-files"
            | "open-settings"
            | "console-log"
            | "notifications.toggle-silence"
            | "pr-auto-review.toggle"
            | "ticket-pickup.toggle"
            | "add-repo"
            | "clone-repo"
            | "create-repo"
            | "add-host"
            | "install-herdr-core"
            | "check-for-updates"
    )
}

fn format_run_feedback(
    outcome: Result<RunScheduleResult, ControlError>,
) -> (Option<String>, Option<String>) {
    match outcome {
        Ok(res) => {
            let status = format!("{}: {}", res.record.schedule_name, res.record.outcome.label());
            let issue = match (res.record.error, res.record.warning) {
                (Some(err), Some(warn)) => Some(format!("{err} (Warning: {warn})")),
                (Some(err), None) => Some(err),
                (None, Some(warn)) => Some(format!("Warning: {warn}")),
                (None, None) => None,
            };
            (Some(status), issue)
        }
        Err(err) => (None, Some(err.message)),
    }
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
        self.set_pr_review_open(false, window, cx);
        self.set_pr_triage_open(false, window, cx);
        self.managing = None;
        self.fan_out_view = None;
        self.claude_cloud = None;
        self.change_reviews = None;
        self.architecture = None;

        let (paths, live, repos, worktrees) = {
            let core = self.core.read(cx);
            (core.paths.clone(), core.live, core.repos.clone(), core.worktrees.clone())
        };
        let view = cx.new(|cx| ScheduledWorkView::new(paths, live, &repos, &worktrees, cx));
        let originating = view.downgrade();
        cx.subscribe_in(&view, window, move |this, _, event: &ScheduledWorkEvent, window, cx| {
            match event {
                ScheduledWorkEvent::OpenWorktree(path) => {
                    this.close_scheduled_work(window, cx);
                    this.select_worktree(&path.clone(), window, cx);
                }
                ScheduledWorkEvent::OpenAgent { agent_id, worktree_path } => {
                    this.open_scheduled_agent(agent_id, worktree_path.as_deref(), window, cx);
                }
                ScheduledWorkEvent::RunNow(id) => {
                    this.run_schedule_now(id.clone(), originating.clone(), cx);
                }
                ScheduledWorkEvent::Close => this.close_scheduled_work(window, cx),
            }
        })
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
        let (repos, worktrees) = {
            let core = self.core.read(cx);
            (core.repos.clone(), core.worktrees.clone())
        };
        view.update(cx, |view, cx| view.set_repos(&repos, &worktrees, cx));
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
            self.core.update(cx, |core, cx| core.ensure_worktree_tree(path, cx));
        }
        if let Some((path, pane_id, tab_id)) = self.core.read(cx).locate_terminal(agent_id) {
            self.reveal_terminal_tab(&path, &pane_id, &tab_id, window, cx);
            return;
        }
        if let Some(path) = worktree_path
            && self.core.read(cx).worktrees.values().flatten().any(|w| w.path == path)
        {
            self.select_worktree(path, window, cx);
            return;
        }
        self.focus_current_tab(window, cx);
        cx.notify();
    }

    /// Execute `Run Now` off the main thread against the app's herdr-core session.
    /// Feedback is bound strictly to `originating` so closing and reopening the
    /// overlay cannot deliver stale status or clear `busy` on a newer instance.
    fn run_schedule_now(
        &mut self,
        schedule_id: String,
        originating: WeakEntity<ScheduledWorkView>,
        cx: &mut Context<Self>,
    ) {
        let (live, paths) = {
            let core = self.core.read(cx);
            (core.live, core.paths.clone())
        };
        if !live {
            let _ = originating.update(cx, |view, cx| {
                view.set_run_feedback(None, Some("Run Now is disabled in tests.".into()), cx);
            });
            return;
        }
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    // `session_name()` may canonicalize paths; compute off the main thread.
                    // Respect any persisted per-schedule `hc_session_override` so Run Now
                    // and launchd always target the exact same herdr-core session.
                    let persisted_session = ScheduleStore::of(&paths)
                        .load()
                        .find(&schedule_id)
                        .ok()
                        .and_then(|s| s.hc_session_override.clone());
                    let session = persisted_session
                        .unwrap_or_else(|| tempest_hc::session_name_for_config_dir(paths.root()));
                    let hc_override = hc_session_override_from_env();
                    let backend = default_scheduler();
                    let notifier = NoopNotifier;
                    let exe_dir = std::env::current_exe()
                        .ok()
                        .and_then(|p| p.parent().map(Path::to_path_buf));
                    let tempest_bin =
                        exe_dir.as_ref().map(|d| d.join("tempest")).filter(|p| p.is_file());
                    let hook_bin =
                        exe_dir.as_ref().map(|d| d.join("tempest-hook")).filter(|p| p.is_file());
                    let connect_session =
                        |session_override: Option<&str>,
                         start_if_stopped: bool|
                         -> Result<Option<Control>, ControlError> {
                            let target_session = session_override
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                                .unwrap_or_else(|| {
                                    tempest_hc::session_name_for_config_dir(paths.root())
                                });
                            let client = if start_if_stopped {
                                let hc =
                                    PathResolver::default().resolve("hc", None).map_err(|_| {
                                        ControlError::new(
                                            503,
                                            "tempest_not_running",
                                            "herdr-core (`hc`) is not installed.",
                                        )
                                    })?;
                                HcClient::connect(&target_session, &hc).map_err(|err| {
                                    ControlError::new(
                                        503,
                                        "tempest_not_running",
                                        format!("Could not reach herdr-core: {err}"),
                                    )
                                })?
                            } else {
                                let socket = tempest_hc::socket_path(&target_session);
                                if !socket.exists() {
                                    return Ok(None);
                                }
                                HcClient::connect_socket(&socket).map_err(|err| {
                                    ControlError::new(
                                        503,
                                        "tempest_not_running",
                                        format!("Could not reach herdr-core: {err}"),
                                    )
                                })?
                            };
                            let mut control =
                                Control::new(client, paths.clone(), Caller::default());
                            control.hook_binary = hook_bin.clone();
                            control.mcp_binary = tempest_bin.clone();
                            control.mcp_hint = tempest_bin.is_some();
                            Ok(Some(control))
                        };
                    let env = ScheduleEnv {
                        paths: &paths,
                        backend: backend.as_ref(),
                        tempest_binary: tempest_bin.as_deref(),
                        hc_session_override: hc_override.as_deref(),
                        connect_session: Some(&connect_session),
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
                this.deliver_run_outcome(originating, outcome, cx);
            });
        })
        .detach();
    }

    fn deliver_run_outcome(
        &mut self,
        originating: WeakEntity<ScheduledWorkView>,
        outcome: Result<RunScheduleResult, ControlError>,
        cx: &mut Context<Self>,
    ) {
        // Only refresh worktrees when an agent actually launched, and do so
        // asynchronously on the background executor via `AppView::refresh_worktrees`.
        if outcome.as_ref().is_ok_and(|res| res.agent.is_some()) {
            self.core.update(cx, |core, cx| core.refresh_worktrees(cx));
        }
        let (status, issue) = format_run_feedback(outcome);
        let _ = originating.update(cx, |view, cx| {
            view.set_run_feedback(status, issue, cx);
        });
        cx.notify();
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
        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());
        let on_disk = ScheduleStore::of(&paths).load();
        assert_eq!(on_disk.schedules.len(), 1);
        assert!(!on_disk.schedules[0].enabled);

        // Seed a history record pointing to an agent tab in the scratch worktree.
        let agent_tab_terminal_id = "sched-agent-tab-1".to_owned();
        view.update_in(cx, |app, window, cx| {
            let pane_id = app.current_pane(cx).unwrap().id.clone();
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
        view.read_with(cx, |app, cx| {
            assert!(app.scheduled_work.is_none());
            assert_eq!(app.selected.as_deref(), Some(worktree.as_str()));
            let selected_tab = app.current_pane(cx).and_then(|p| p.selected_tab());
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

    #[gpui_kit::test]
    fn ui_preserves_hc_session_override_drops_stale_refreshes_and_scopes_run_feedback(
        cx: &mut TestAppContext,
    ) {
        use std::sync::Arc;
        use tempest_core::schedule::{LaunchdScheduler, channel_schedule_prefix};

        let (_scratch, view, cx) = app_on_repo(cx);
        let agents_dir = tempfile::tempdir().unwrap();
        let backend =
            Arc::new(LaunchdScheduler::custom(agents_dir.path(), channel_schedule_prefix(), false));

        view.update_in(cx, |app, window, cx| app.run_command("scheduled-work", window, cx));
        let sw = view.read_with(cx, |app, _| app.scheduled_work.clone().unwrap());
        sw.update_in(cx, |sw, window, cx| {
            sw.set_test_scheduler(backend.clone(), Some("custom-hc-session".into()));
            sw.open_new_editor(window, cx);
            sw.set_editor_test_fields("Routed", "check", PermissionMode::Default, window, cx);
            sw.save_editor(cx);
        });

        eventually(cx, "schedule saved with plist", |cx| {
            sw.read_with(cx, |sw, _| sw.schedule_count() == 1)
        });
        let id = sw.read_with(cx, |sw, _| sw.schedule_ids()[0].clone());
        let plist = agents_dir.path().join(format!("com.tempest.app.dev.schedule.{id}.plist"));
        let xml = std::fs::read_to_string(&plist).unwrap();
        assert!(xml.contains("TEMPEST_HC_SESSION"), "{xml}");
        assert!(xml.contains("custom-hc-session"), "{xml}");

        // Disable then re-enable from a GUI with NO TEMPEST_HC_SESSION override ->
        // the persisted schedule routing MUST still preserve `custom-hc-session`!
        sw.update(cx, |sw, cx| {
            sw.set_test_scheduler(backend.clone(), None);
            sw.toggle_enabled(id.clone(), false, cx);
        });
        eventually(cx, "paused", |cx| {
            sw.read_with(cx, |sw, _| sw.schedule_enabled(&id) == Some(false))
        });
        sw.update(cx, |sw, cx| sw.toggle_enabled(id.clone(), true, cx));
        eventually(cx, "re-enabled", |cx| {
            sw.read_with(cx, |sw, _| sw.schedule_enabled(&id) == Some(true))
        });
        let xml_after = std::fs::read_to_string(&plist).unwrap();
        assert!(xml_after.contains("custom-hc-session"), "{xml_after}");

        // Reordered refresh completion from an older generation is dropped.
        let current_gen = sw.read_with(cx, |sw, _| sw.current_refresh_gen());
        sw.update(cx, |sw, cx| {
            sw.inject_refresh_completion(current_gen.saturating_sub(1), Vec::new(), Vec::new(), cx);
        });
        assert_eq!(sw.read_with(cx, |sw, _| sw.schedule_count()), 1, "stale refresh ignored");

        // Closing and reopening Scheduled Work isolates Run Now feedback to the originating view.
        let old_weak = sw.downgrade();
        view.update_in(cx, |app, window, cx| {
            app.close_scheduled_work(window, cx);
            app.open_scheduled_work(window, cx);
        });
        let sw_new = view.read_with(cx, |app, _| app.scheduled_work.clone().unwrap());
        sw_new.update(cx, |sw, _| sw.set_busy_for_test(true));
        view.update(cx, |app, cx| {
            app.run_schedule_now(id.clone(), old_weak, cx);
        });
        cx.run_until_parked();
        assert!(
            sw_new.read_with(cx, |sw, _| sw.is_busy()),
            "feedback from a closed overlay must not clear busy on a newer overlay"
        );
    }

    #[gpui_kit::test]
    fn stale_ui_editor_preserves_concurrent_cli_pause_and_permission_downgrade(
        cx: &mut TestAppContext,
    ) {
        use std::sync::Arc;
        use tempest_control::schedule::{
            EditScheduleParams, NoopNotifier, ScheduleEnv, edit_schedule,
        };
        use tempest_core::schedule::{LaunchdScheduler, channel_schedule_prefix};

        let (_scratch, view, cx) = app_on_repo(cx);
        let agents_dir = tempfile::tempdir().unwrap();
        let backend =
            Arc::new(LaunchdScheduler::custom(agents_dir.path(), channel_schedule_prefix(), false));

        view.update_in(cx, |app, window, cx| app.run_command("scheduled-work", window, cx));
        let sw = view.read_with(cx, |app, _| app.scheduled_work.clone().unwrap());
        sw.update_in(cx, |sw, window, cx| {
            sw.set_test_scheduler(backend.clone(), None);
            sw.open_new_editor(window, cx);
            sw.set_editor_test_fields("Risky Job", "do work", PermissionMode::Bypass, window, cx);
            sw.save_editor(cx);
        });
        eventually(cx, "bypass schedule created", |cx| {
            sw.read_with(cx, |sw, _| sw.schedule_count() == 1 && !sw.has_editor())
        });
        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());
        let initial = ScheduleStore::of(&paths).load().schedules.remove(0);
        let plist =
            agents_dir.path().join(format!("com.tempest.app.dev.schedule.{}.plist", initial.id));
        assert!(initial.enabled);
        assert_eq!(initial.permission_mode, PermissionMode::Bypass);
        assert!(plist.is_file());

        // Open the UI editor capturing enabled=true, permission_mode=Bypass.
        sw.update_in(cx, |sw, window, cx| {
            sw.open_edit_editor(&initial, window, cx);
        });

        // Concurrently pause AND downgrade permissions to Default from the CLI.
        let notifier = NoopNotifier;
        let cli_env = ScheduleEnv {
            paths: &paths,
            backend: backend.as_ref(),
            tempest_binary: Some(std::path::Path::new("/usr/local/bin/tempest")),
            hc_session_override: None,
            connect_session: None,
            notifier: &notifier,
            on_host: false,
            cwd: "",
        };
        edit_schedule(
            &cli_env,
            &initial.id,
            EditScheduleParams {
                enabled: Some(false),
                permission_mode: Some(PermissionMode::Default),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!plist.exists(), "CLI pause uninstalled the plist");

        // Now make a name-only edit in the already-open UI editor and save.
        sw.update_in(cx, |sw, window, cx| {
            sw.set_editor_name_for_test("Renamed Safely", window, cx);
            sw.save_editor(cx);
        });
        eventually(cx, "name-only edit saved", |cx| {
            sw.read_with(cx, |sw, _| !sw.has_editor() && !sw.is_busy())
        });

        // Concurrent CLI pause & permission downgrade MUST NOT be clobbered!
        let after = ScheduleStore::of(&paths).load().schedules.remove(0);
        assert_eq!(after.name, "Renamed Safely");
        assert!(!after.enabled, "UI name-only edit must not re-enable paused schedule");
        assert_eq!(
            after.permission_mode,
            PermissionMode::Default,
            "UI name-only edit must not restore Bypass permission mode"
        );
        assert!(!plist.exists(), "UI name-only edit must not reinstall LaunchAgent");
    }

    #[gpui_kit::test]
    fn ui_run_now_surfaces_record_warning_when_history_append_fails(cx: &mut TestAppContext) {
        use tempest_control::schedule::RunScheduleResult;

        let (_scratch, view, cx) = app_on_repo(cx);
        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());

        // Force a real HistoryStore::append failure by replacing history.jsonl with a directory.
        let history = HistoryStore::of(&paths);
        std::fs::create_dir_all(history.path()).unwrap();
        let mut record = RunRecord {
            id: "run-warn-1".into(),
            schedule_id: "s-warn".into(),
            schedule_name: "Nightly".into(),
            started_at: "2026-12-03T09:00:00.000Z".into(),
            scheduled_for: None,
            trigger: RunTrigger::Manual,
            outcome: RunOutcome::Launched,
            worktree_path: None,
            agent_id: Some("agent-1".into()),
            error: None,
            warning: None,
            unknown: Map::new(),
        };
        let append_err = history.append(&record).unwrap_err();
        record.warning = Some(format!("Failed to persist run history: {append_err}"));

        view.update_in(cx, |app, window, cx| app.run_command("scheduled-work", window, cx));
        let sw = view.read_with(cx, |app, _| app.scheduled_work.clone().unwrap());
        let weak = sw.downgrade();

        view.update(cx, |app, cx| {
            app.deliver_run_outcome(
                weak,
                Ok(RunScheduleResult { record, agent: None, prepare_script_error: None }),
                cx,
            );
        });
        cx.run_until_parked();

        sw.read_with(cx, |sw, _| {
            let (status, issue) = sw.feedback_state();
            assert_eq!(status, Some("Nightly: Launched"));
            assert!(
                issue.is_some_and(|w| w.contains("Failed to persist run history")),
                "Run Now warning must be surfaced in UI feedback, got: {issue:?}"
            );
        });
    }
}
