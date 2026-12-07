//! Change Review from the app: "Review Changes" has two reviewers check the
//! selected worktree's change and opens the report as a page beside the
//! work; "Show Last Change Review" opens the newest one again.
//!
//! The review itself is `tempest_core::change_review`, run as the command
//! line runs it (`tempest_control::review::run`), on a background thread: it
//! takes minutes. These commands are the user's own, so they work whatever
//! Settings → Agents → Change Review says about agents.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

use gpui_kit::prelude::*;
use gpui_kit::{Context, Window};
use tempest_core::change_review::{ReviewReport, Tier, page};
use tempest_core::config::Paths;

use super::AppView;
use crate::change_review_view::{ChangeReviewView, ChangeReviewViewEvent};

/// Commands that leave Change Reviews open: those that do not show anything it
/// covers (the worktree, sidebar, Session panel, or Run pane).
pub(super) fn keeps_change_reviews(command_id: &str) -> bool {
    matches!(
        command_id,
        "change-review.open"
            | "change-review.run"
            | "palette.toggle"
            | "palette.files"
            | "palette.recent-files"
            | "find-in-files"
            | "replace-in-files"
            | "open-settings"
            | "notifications.toggle-silence"
            | "add-repo"
            | "clone-repo"
            | "add-host"
            | "install-herdr-core"
            | "check-for-updates"
    )
}

/// Worktrees with a review running. Shared by every window: a second review
/// of the same change would only spend the agents' quota twice.
static REVIEWING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// What the notice says when a review is done.
fn outcome(name: &str, report: &ReviewReport) -> String {
    let fix = report.in_tier(Tier::Fix).count();
    let ask = report.in_tier(Tier::Ask).count();
    if fix + ask == 0 {
        return format!("Change review of {name}: no findings.");
    }
    format!(
        "Change review of {name}: {} to fix, {ask} to ask about first.",
        plural(fix, "finding", "findings"),
    )
}

impl AppView {
    fn say(&mut self, message: String, cx: &mut Context<Self>) {
        self.notice = Some(message);
        cx.notify();
    }

    fn worktree_name(path: &str) -> String {
        path.trim_end_matches('/').rsplit('/').next().unwrap_or(path).to_owned()
    }

    /// Toggle the Change Reviews overlay screen.
    pub(super) fn toggle_change_reviews(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.change_reviews.is_some() {
            self.close_change_reviews(window, cx);
        } else {
            self.open_change_reviews(None, None, window, cx);
        }
    }

    /// Open the Change Reviews screen, optionally focused on a specific worktree
    /// and/or review id.
    pub(super) fn open_change_reviews(
        &mut self,
        worktree_override: Option<String>,
        review_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target_wt = worktree_override.or_else(|| {
            self.selected.clone().filter(|path| !tempest_core::hosts::is_host_path(path))
        });
        if let Some(view) = self.change_reviews.clone() {
            view.update(cx, |view, cx| view.focus_worktree(target_wt, review_id, cx));
            self.focus.focus(window, cx);
            cx.notify();
            return;
        }
        self.set_pr_review_open(false, window, cx);
        self.managing = None;
        self.fan_out_view = None;
        self.scheduled_work = None;
        self.claude_cloud = None;

        let (paths, repos, worktrees) = {
            let core = self.core.read(cx);
            (core.paths.clone(), core.repos.clone(), core.worktrees.clone())
        };
        let view = cx.new(|cx| {
            let mut v = ChangeReviewView::new(paths, target_wt.clone(), &repos, &worktrees, cx);
            if review_id.is_some() {
                v.focus_worktree(target_wt, review_id, cx);
            }
            v
        });
        cx.subscribe_in(
            &view,
            window,
            move |this, _, event: &ChangeReviewViewEvent, window, cx| match event {
                ChangeReviewViewEvent::StartReview { worktree } => {
                    this.review_changes_for(worktree.clone(), window, cx);
                }
                ChangeReviewViewEvent::OpenCurrentFile { worktree, path, line } => {
                    this.close_change_reviews(window, cx);
                    if this.selected.as_deref() != Some(worktree.as_str())
                        && this
                            .core
                            .read(cx)
                            .worktrees
                            .values()
                            .flatten()
                            .any(|w| w.path == *worktree)
                    {
                        this.select_worktree(&worktree.clone(), window, cx);
                    }
                    let full = PathBuf::from(worktree).join(path);
                    let full_str = full.to_string_lossy().into_owned();
                    this.open_file(&full_str, *line, None, window, cx);
                }
                ChangeReviewViewEvent::OpenMarkdownReport { report } => {
                    let paths = this.core.read(cx).paths.clone();
                    let worktree = report.worktree.clone();
                    this.close_change_reviews(window, cx);
                    if this.selected.as_deref() != Some(worktree.as_str())
                        && this
                            .core
                            .read(cx)
                            .worktrees
                            .values()
                            .flatten()
                            .any(|w| w.path == worktree)
                    {
                        this.select_worktree(&worktree, window, cx);
                    }
                    match page::save_page(&paths, report) {
                        Ok(file) => this.open_in_viewer(&file.to_string_lossy(), window, cx),
                        Err(err) => this.say(err, cx),
                    }
                }
                ChangeReviewViewEvent::OpenWorktree(path) => {
                    this.close_change_reviews(window, cx);
                    this.select_worktree(&path.clone(), window, cx);
                }
                ChangeReviewViewEvent::Close => this.close_change_reviews(window, cx),
            },
        )
        .detach();
        self.change_reviews = Some(view);
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn close_change_reviews(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.change_reviews.take().is_some() {
            self.focus_current_tab(window, cx);
            cx.notify();
        }
    }

    pub(super) fn sync_change_reviews(&mut self, cx: &mut Context<Self>) {
        let Some(view) = self.change_reviews.clone() else {
            return;
        };
        let (repos, worktrees) = {
            let core = self.core.read(cx);
            (core.repos.clone(), core.worktrees.clone())
        };
        view.update(cx, |view, cx| view.set_repos(&repos, &worktrees, cx));
    }

    /// Start a review of the selected worktree's change.
    pub(super) fn review_changes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(worktree) = self.selected.clone() else {
            return self.say("Select a worktree to review its changes.".to_owned(), cx);
        };
        self.review_changes_for(worktree, window, cx);
    }

    /// Start a review of a specific worktree's change.
    pub(super) fn review_changes_for(
        &mut self,
        worktree: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = Self::worktree_name(&worktree);
        if !REVIEWING.lock().is_ok_and(|mut running| running.insert(worktree.clone())) {
            return self.say(format!("A change review of {name} is already running."), cx);
        }
        self.say(
            format!("Reviewing the changes in {name}. This takes a few minutes; the report opens when it is done."),
            cx,
        );
        if let Some(panel) = self.session_panel.clone() {
            panel.update(cx, |panel, cx| panel.refresh_now(cx));
        }
        if let Some(view) = self.change_reviews.clone() {
            view.update(cx, |view, cx| view.refresh(cx));
        }
        let paths = self.core.read(cx).paths.clone();
        cx.spawn_in(window, async move |this, cx| {
            let (run_paths, path) = (paths.clone(), PathBuf::from(&worktree));
            let reviewed = cx
                .background_executor()
                .spawn(async move {
                    let ask = tempest_control::review::Ask {
                        worktree: path,
                        invoked_by: Some("app".to_owned()),
                        ..Default::default()
                    };
                    tempest_control::review::run(&run_paths, &ask)
                })
                .await;
            if let Ok(mut running) = REVIEWING.lock() {
                running.remove(&worktree);
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.change_review_finished(&paths, &worktree, reviewed, window, cx);
            });
        })
        .detach();
    }

    /// Say how a review went, and open its page if its worktree is still the
    /// one in front.
    pub(super) fn change_review_finished(
        &mut self,
        paths: &Paths,
        worktree: &str,
        reviewed: Result<ReviewReport, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(panel) = self.session_panel.clone() {
            panel.update(cx, |panel, cx| panel.refresh_now(cx));
        }
        if let Some(view) = self.change_reviews.clone() {
            view.update(cx, |view, cx| view.refresh(cx));
        }
        let name = Self::worktree_name(worktree);
        let report = match reviewed {
            Ok(report) => report,
            Err(error) => {
                return self.say(format!("Change review of {name}: {error}"), cx);
            }
        };
        let mut notice = outcome(&name, &report);
        match page::save_page(paths, &report) {
            Ok(file)
                if self.selected.as_deref() == Some(worktree) && self.change_reviews.is_none() =>
            {
                self.open_in_viewer(&file.to_string_lossy(), window, cx);
            }
            Ok(_) => notice.push_str(" Show Last Change Review opens it from that worktree."),
            Err(error) => notice = format!("{notice} {error}"),
        }
        self.say(notice, cx);
    }

    /// Open the newest review of the selected worktree again.
    pub(super) fn show_last_change_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(worktree) = self.selected.clone() else {
            return;
        };
        let paths = self.core.read(cx).paths.clone();
        cx.spawn_in(window, async move |this, cx| {
            let lookup = (paths.clone(), worktree.clone());
            let found = cx
                .background_executor()
                .spawn(async move {
                    let report = page::latest_report(&lookup.0, &lookup.1)?;
                    Some(page::save_page(&lookup.0, &report))
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match found {
                Some(Ok(file)) if this.selected.as_deref() == Some(worktree.as_str()) => {
                    this.open_in_viewer(&file.to_string_lossy(), window, cx);
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => this.say(error, cx),
                None => this.say(
                    format!(
                        "{} has not had a change review. Review Changes starts one.",
                        Self::worktree_name(&worktree)
                    ),
                    cx,
                ),
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::TestAppContext;
    use serde_json::json;
    use tempest_core::change_review::save_report;
    use tempest_core::types::PaneTabKind;

    use super::super::test_support::{app_on_repo, eventually};
    use super::*;

    fn report(id: &str, worktree: &str, tiers: &[&str]) -> ReviewReport {
        let findings: Vec<serde_json::Value> = tiers
            .iter()
            .map(|tier| {
                json!({
                    "id": "F1", "tier": tier, "severity": "major", "title": "Number lost",
                    "file": "notes.txt", "line": 1, "failureScenario": "A reader gets it wrong.",
                    "consequence": "wrong_result", "trigger": "normal_use", "origin": "introduced",
                    "evidence": "", "rule": "", "security": false, "reviewers": ["Claude"],
                    "corroborated": false, "grounded": false, "why": "one reviewer only",
                })
            })
            .collect();
        serde_json::from_value(json!({
            "schemaVersion": 1, "id": id, "worktree": worktree, "baseName": "main", "base": "b",
            "head": "h", "createdAtMs": 5, "filesChanged": 1, "additions": 1, "deletions": 0,
            "reviewers": [{ "agent": "Claude", "summary": "", "reported": 1 }],
            "findings": findings, "notes": [],
        }))
        .unwrap()
    }

    #[gpui_kit::test]
    fn a_finished_review_opens_as_a_page_and_can_be_shown_again(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());
        let viewer_tabs = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| {
                let (_, tree) = app.current_tree(cx).unwrap();
                tree.all_panes()
                    .into_iter()
                    .flat_map(|pane| pane.tabs.iter())
                    .filter(|tab| tab.kind == PaneTabKind::MarkdownViewer)
                    .filter_map(|tab| tab.markdown_file_path.clone())
                    .collect::<Vec<String>>()
            })
        };

        // Nothing reviewed yet: said, and nothing opened.
        view.update_in(cx, |app, window, cx| {
            app.run_command("change-review.show-last", window, cx)
        });
        eventually(cx, "no review yet is said", |cx| {
            view.read_with(cx, |app, _| {
                app.notice.as_deref().is_some_and(|n| n.contains("has not had a change review"))
            })
        });
        assert!(viewer_tabs(cx).is_empty());

        // A review that failed says why.
        view.update_in(cx, |app, window, cx| {
            let failed = Err("There is nothing to review: no changes against main.".to_owned());
            app.change_review_finished(&paths, &scratch.worktree, failed, window, cx);
        });
        let notice = view.read_with(cx, |app, _| app.notice.clone().unwrap());
        assert!(notice.contains("nothing to review"), "{notice}");

        // One that finished is summed up and opened beside the work.
        let done = report("cr-app-1", &scratch.worktree, &["fix", "ask", "withheld"]);
        save_report(&paths, &done).unwrap();
        view.update_in(cx, |app, window, cx| {
            app.change_review_finished(&paths, &scratch.worktree, Ok(done), window, cx);
        });
        let notice = view.read_with(cx, |app, _| app.notice.clone().unwrap());
        assert!(notice.contains("1 finding to fix, 1 to ask about first"), "{notice}");
        let tabs = viewer_tabs(cx);
        assert_eq!(tabs.len(), 1);
        assert!(tabs[0].ends_with("change-reviews/cr-app-1.md"), "{tabs:?}");
        let page = std::fs::read_to_string(&tabs[0]).unwrap();
        assert!(page.contains("## Fix (1)") && page.contains("## Ask first (1)"));

        // Showing it again finds the same page, in the same tab.
        view.update_in(cx, |app, window, cx| {
            app.run_command("change-review.show-last", window, cx)
        });
        cx.run_until_parked();
        assert_eq!(viewer_tabs(cx), tabs);

        // A clean one says so.
        let clean = report("cr-app-2", "/somewhere/else", &[]);
        view.update_in(cx, |app, window, cx| {
            app.change_review_finished(&paths, "/somewhere/else", Ok(clean), window, cx);
        });
        let notice = view.read_with(cx, |app, _| app.notice.clone().unwrap());
        assert!(notice.contains("no findings"), "{notice}");
        // Its worktree is not the one in front, so nothing more is opened.
        assert!(notice.contains("Show Last Change Review"), "{notice}");
        assert_eq!(viewer_tabs(cx).len(), 1);
    }

    #[gpui_kit::test]
    fn change_reviews_screen_shows_per_worktree_runs_and_at_review_time_snapshots(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::Modifiers;
        use std::collections::BTreeMap;
        use tempest_core::change_review::snapshot::{ReviewSnapshot, SnapshotFile, save_snapshot};

        let (scratch, view, cx) = app_on_repo(cx);
        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());

        // Save two reviews for the scratch worktree (with an at-review-time snapshot
        // that differs from the current file on disk) and one for another worktree.
        let mut r1 = report("cr-vis-1", &scratch.worktree, &["fix", "ask", "withheld"]);
        r1.created_at_ms = 100;
        r1.invoked_by = Some("mcp".to_owned());
        r1.request = Some("Add visualization.".to_owned());
        save_report(&paths, &r1).unwrap();

        let mut snap_files = BTreeMap::new();
        snap_files.insert(
            "notes.txt".to_owned(),
            SnapshotFile {
                content: "original line at review time\nsecond line\n".to_owned(),
                truncated: false,
            },
        );
        save_snapshot(
            &paths,
            &ReviewSnapshot {
                review_id: "cr-vis-1".to_owned(),
                worktree: scratch.worktree.clone(),
                base: "b".to_owned(),
                head: "h".to_owned(),
                diff_text: String::new(),
                diff_truncated: false,
                files: snap_files,
            },
        )
        .unwrap();
        // Mutate the live file on disk after the review ran.
        std::fs::write(scratch.repo.join("notes.txt"), "edited after review\n").unwrap();

        let mut r2 = report("cr-vis-2", &scratch.worktree, &[]);
        r2.created_at_ms = 50;
        save_report(&paths, &r2).unwrap();

        let mut other = report("cr-other-1", "/tmp/another-worktree", &["fix"]);
        other.created_at_ms = 200;
        save_report(&paths, &other).unwrap();

        // Open the Change Reviews screen via command.
        view.update_in(cx, |app, window, cx| {
            app.run_command("change-review.open", window, cx);
        });
        eventually(cx, "change reviews screen loads worktree reports", |cx| {
            view.read_with(cx, |app, cx| {
                app.change_reviews.as_ref().is_some_and(|v| v.read(cx).report_count() == 2)
            })
        });
        assert!(view.read_with(cx, |app, _| app.is_window_covered()));
        // Defaults to the selected worktree and picks its newest report.
        assert_eq!(
            view.read_with(cx, |app, cx| {
                app.change_reviews
                    .as_ref()
                    .and_then(|v| v.read(cx).selected_report_id().map(str::to_owned))
            }),
            Some("cr-vis-1".to_owned())
        );

        // Clicking the finding's file link opens the inline at-review-time snapshot viewer.
        let link_at =
            cx.debug_bounds("cr-finding-link-0").expect("finding file link is rendered").center();
        cx.simulate_click(link_at, Modifiers::default());
        eventually(cx, "at-review-time snapshot finishes loading", |cx| {
            view.read_with(cx, |app, cx| {
                app.change_reviews.as_ref().and_then(|v| v.read(cx).preview_summary()).is_some_and(
                    |(path, line, origin)| {
                        path == "notes.txt"
                            && line == Some(1)
                            && origin.as_deref() == Some("At review time")
                    },
                )
            })
        });
        assert!(cx.debug_bounds("cr-file-preview").is_some());

        // Clicking "Open Live" closes the overlay and opens the live file in the editor.
        let live_at =
            cx.debug_bounds("cr-preview-open-live").expect("Open Live button is rendered").center();
        cx.simulate_click(live_at, Modifiers::default());
        cx.run_until_parked();
        assert!(view.read_with(cx, |app, _| app.change_reviews.is_none()));
        let editor_paths: Vec<String> = view.read_with(cx, |app, cx| {
            let (_, tree) = app.current_tree(cx).unwrap();
            tree.all_panes()
                .into_iter()
                .flat_map(|p| p.tabs.iter())
                .filter(|t| t.kind == PaneTabKind::Editor)
                .filter_map(|t| t.editor_file_path.clone())
                .collect()
        });
        assert!(editor_paths.iter().any(|p| p.ends_with("notes.txt")), "{editor_paths:?}");
    }

    #[gpui_kit::test]
    fn sidebar_active_change_review_opens_change_reviews_screen(cx: &mut TestAppContext) {
        use gpui_kit::Modifiers;
        use tempest_core::change_review::progress::{
            ReviewProgress, ReviewStage, ReviewerTaskProgress, TaskState, save_progress,
        };

        let (scratch, view, cx) = app_on_repo(cx);
        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());

        let now = tempest_core::time::now_ms();
        save_progress(
            &paths,
            &ReviewProgress {
                id: "cr-sidebar-run".to_owned(),
                worktree: scratch.worktree.clone(),
                pid: std::process::id(),
                started_at_ms: now.saturating_sub(10_000),
                updated_at_ms: now,
                stage: ReviewStage::Checking,
                invoked_by: Some("mcp".to_owned()),
                base_name: Some("main".to_owned()),
                files_changed: 1,
                additions: 10,
                deletions: 2,
                reviewers: vec![ReviewerTaskProgress {
                    label: "Claude".to_owned(),
                    state: TaskState::Done,
                    reported: 3,
                    error: None,
                }],
                check_total: 2,
                check_completed: 1,
                findings_so_far: 3,
                detail: Some("Claude verifying 3 candidate findings".to_owned()),
            },
        )
        .unwrap();

        // Ensure right sidebar (Session panel) is visible and refresh it.
        view.update_in(cx, |app, window, cx| {
            if !app.session_panel_visible {
                app.run_command("session-panel.toggle", window, cx);
            }
            app.sync_session_panel(window, cx);
            if let Some(panel) = app.session_panel.clone() {
                panel.update(cx, |panel, cx| panel.refresh_now(cx));
            }
        });
        eventually(cx, "right sidebar displays active review card", |cx| {
            cx.debug_bounds("panel-change-review-active").is_some()
        });

        let card_at = cx.debug_bounds("panel-change-review-active").unwrap().center();
        cx.simulate_click(card_at, Modifiers::default());
        eventually(cx, "clicking sidebar card opens Change Reviews screen on active run", |cx| {
            view.read_with(cx, |app, cx| {
                app.change_reviews.as_ref().is_some_and(|v| v.read(cx).active_count() == 1)
            })
        });
    }
}
