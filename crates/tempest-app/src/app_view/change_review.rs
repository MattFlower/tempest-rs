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
use tempest_core::change_review::{ReviewReport, Tier, page, scope};
use tempest_core::config::Paths;
use tempest_core::review_stats::{self, ReviewSource, ReviewTelemetryEvent};
use tempest_core::time::now_ms;

use super::AppView;
use crate::change_review_view::{ChangeReviewView, ChangeReviewViewEvent};

/// Commands that leave Change Reviews open: those that do not show anything it
/// covers (the worktree, sidebar, Session panel, or Run pane).
pub(super) fn keeps_change_reviews(command_id: &str) -> bool {
    matches!(
        command_id,
        "change-review.open"
            | "change-review.run"
            | "change-review.show-last"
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
    let later = match report.in_tier(Tier::FollowUp).count() {
        0 => String::new(),
        count => format!(" {} for you to decide on.", plural(count, "follow-up", "follow-ups")),
    };
    if fix + ask == 0 {
        return format!("Change review of {name}: no findings.{later}");
    }
    format!(
        "Change review of {name}: {} to fix, {ask} to ask about first.{later}",
        plural(fix, "finding", "findings"),
    )
}

impl AppView {
    fn say(&mut self, message: String, cx: &mut Context<Self>) {
        self.notice.set(message);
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
            self.selected.clone().filter(|path| tempest_core::cloud_worktrees::is_local_path(path))
        });
        if let Some(view) = self.change_reviews.clone() {
            view.update(cx, |view, cx| view.focus_worktree(target_wt, review_id, cx));
            self.focus.focus(window, cx);
            cx.notify();
            return;
        }
        self.set_pr_review_open(false, window, cx);
        self.set_pr_triage_open(false, window, cx);
        self.managing = None;
        self.fan_out_view = None;
        self.scheduled_work = None;
        self.claude_cloud = None;
        self.architecture = None;

        let (paths, repos, worktrees) = {
            let core = self.core.read(cx);
            (core.paths.clone(), core.repos.clone(), core.worktrees.clone())
        };
        let view = cx.new(|cx| {
            ChangeReviewView::new(paths, target_wt.clone(), review_id, &repos, &worktrees, cx)
        });
        cx.subscribe_in(
            &view,
            window,
            move |this, _, event: &ChangeReviewViewEvent, window, cx| match event {
                ChangeReviewViewEvent::StartReview { worktree } => {
                    this.review_changes_for(worktree.clone(), window, cx);
                }
                ChangeReviewViewEvent::OpenCurrentFile { worktree, path, line } => {
                    this.open_change_review_live_file(worktree, path, *line, window, cx);
                }
                ChangeReviewViewEvent::OpenMarkdownReport { report } => {
                    this.open_change_review_markdown(report.as_ref().clone(), window, cx);
                }
                ChangeReviewViewEvent::OpenWorktree(path) => {
                    this.open_change_review_worktree(path, window, cx);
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

    /// Resolve a worktree path from a review report against currently registered
    /// local worktrees (matching exact or canonicalized paths off the main thread).
    fn resolve_registered_worktree_sync(&self, path: &str, cx: &gpui_kit::App) -> Option<String> {
        let trimmed = path.trim_end_matches('/');
        self.core
            .read(cx)
            .worktrees
            .values()
            .flatten()
            .filter(|w| !tempest_core::hosts::is_host_path(&w.path))
            .find(|w| w.path.trim_end_matches('/') == trimmed)
            .map(|w| w.path.clone())
    }

    /// Route an action to the primary window that owns `registered_worktree`
    /// (or select it in this window if no other primary window owns it).
    fn run_in_worktree_window(
        &mut self,
        registered_worktree: String,
        window: &mut Window,
        cx: &mut Context<Self>,
        action: impl FnOnce(&mut AppView, &mut Window, &mut Context<AppView>) + 'static,
    ) {
        let other_owner = self
            .core
            .read(cx)
            .primary_window_for(&registered_worktree)
            .filter(|w| w.id != self.window_id)
            .map(|w| (w.handle, w.view.clone()));
        self.close_change_reviews(window, cx);
        self.architecture = None;
        if let Some((handle, view)) = other_owner {
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, other_window, cx| {
                    other_window.activate_window();
                    let _ = view.update(cx, |app, cx| {
                        app.set_pr_review_open(false, other_window, cx);
                        app.set_pr_triage_open(false, other_window, cx);
                        app.managing = None;
                        app.fan_out_view = None;
                        app.scheduled_work = None;
                        app.claude_cloud = None;
                        app.change_reviews = None;
                        app.architecture = None;
                        action(app, other_window, cx);
                        cx.notify();
                    });
                });
            });
            return;
        }
        if self.selected.as_deref() != Some(registered_worktree.as_str()) {
            self.select_worktree(&registered_worktree, window, cx);
        }
        if self.selected.as_deref() == Some(registered_worktree.as_str()) {
            action(self, window, cx);
        }
    }

    pub(super) fn open_change_review_worktree(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(reg) = self.resolve_registered_worktree_sync(path, cx) {
            self.run_in_worktree_window(reg, window, cx, |_, _, _| {});
            return;
        }
        // Fallback: resolve symlinks off the main thread in case the report
        // recorded a canonicalized spelling of a registered worktree.
        let candidates: Vec<String> = self
            .core
            .read(cx)
            .worktrees
            .values()
            .flatten()
            .filter(|w| !tempest_core::hosts::is_host_path(&w.path))
            .map(|w| w.path.clone())
            .collect();
        let wanted = path.to_owned();
        let wanted_for_msg = wanted.clone();
        cx.spawn_in(window, async move |this, cx| {
            let matched = cx
                .background_executor()
                .spawn(async move {
                    candidates.into_iter().find(|cand| {
                        tempest_core::change_review::progress::same_worktree(cand, &wanted)
                    })
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match matched {
                Some(reg) => {
                    this.run_in_worktree_window(reg, window, cx, |_, _, _| {});
                }
                None => this.say(
                    format!(
                        "Worktree {} is no longer registered in Tempest.",
                        Self::worktree_name(&wanted_for_msg)
                    ),
                    cx,
                ),
            });
        })
        .detach();
    }

    pub(super) fn open_change_review_live_file(
        &mut self,
        worktree: &str,
        path: &str,
        line: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(rel) = scope::relative_path(std::path::Path::new(worktree), path) else {
            return self.say("Refused to open file outside the reviewed worktree.".to_owned(), cx);
        };
        if let Some(reg) = self.resolve_registered_worktree_sync(worktree, cx) {
            let full_str = PathBuf::from(&reg).join(&rel).to_string_lossy().into_owned();
            self.run_in_worktree_window(reg, window, cx, move |app, window, cx| {
                app.open_file(&full_str, line, None, window, cx);
            });
            return;
        }
        let candidates: Vec<String> = self
            .core
            .read(cx)
            .worktrees
            .values()
            .flatten()
            .filter(|w| !tempest_core::hosts::is_host_path(&w.path))
            .map(|w| w.path.clone())
            .collect();
        let wanted = worktree.to_owned();
        let wanted_for_msg = wanted.clone();
        cx.spawn_in(window, async move |this, cx| {
            let matched = cx
                .background_executor()
                .spawn(async move {
                    candidates.into_iter().find(|cand| {
                        tempest_core::change_review::progress::same_worktree(cand, &wanted)
                    })
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match matched {
                Some(reg) => {
                    let full_str = PathBuf::from(&reg).join(&rel).to_string_lossy().into_owned();
                    this.run_in_worktree_window(reg, window, cx, move |app, window, cx| {
                        app.open_file(&full_str, line, None, window, cx);
                    });
                }
                None => this.say(
                    format!(
                        "Cannot open live file: worktree {} is no longer registered in Tempest.",
                        Self::worktree_name(&wanted_for_msg)
                    ),
                    cx,
                ),
            });
        })
        .detach();
    }

    fn open_change_review_markdown(
        &mut self,
        report: ReviewReport,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paths = self.core.read(cx).paths.clone();
        let candidates: Vec<String> = self
            .core
            .read(cx)
            .worktrees
            .values()
            .flatten()
            .filter(|w| !tempest_core::hosts::is_host_path(&w.path))
            .map(|w| w.path.clone())
            .collect();
        let report_wt = report.worktree.clone();
        let report_wt_for_msg = report_wt.clone();
        cx.spawn_in(window, async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let Some(reg) = candidates.into_iter().find(|cand| {
                        tempest_core::change_review::progress::same_worktree(cand, &report_wt)
                    }) else {
                        return Ok(None);
                    };
                    let saved = page::save_page(&paths, &report)?;
                    Ok::<_, String>(Some((reg, saved)))
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match outcome {
                Err(err) => this.say(err, cx),
                Ok(Some((reg, file))) => {
                    let file_str = file.to_string_lossy().into_owned();
                    this.run_in_worktree_window(reg, window, cx, move |app, window, cx| {
                        app.open_in_viewer(&file_str, window, cx);
                    });
                }
                Ok(None) => this.say(
                    format!(
                        "Cannot open Markdown tab: worktree {} is no longer registered in Tempest.",
                        Self::worktree_name(&report_wt_for_msg)
                    ),
                    cx,
                ),
            });
        })
        .detach();
    }

    /// Start a review of the selected worktree's change (or the worktree currently
    /// targeted in the Change Reviews screen when it is open).
    pub(super) fn review_changes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let worktree = if let Some(view) = self.change_reviews.as_ref() {
            view.read(cx).target_worktree_for_review()
        } else {
            self.selected.clone()
        };
        let Some(worktree) = worktree else {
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
                        source: ReviewSource::App,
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
                self.record_change_review_page_opened(worktree, &report.id, "finished", cx);
            }
            Ok(_) => notice.push_str(" Show Last Change Review opens it from that worktree."),
            Err(error) => notice = format!("{notice} {error}"),
        }
        self.say(notice, cx);
    }

    /// Open the newest review of the selected worktree (or the worktree
    /// targeted in Change Reviews when that screen is open) again.
    pub(super) fn show_last_change_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let from_overlay = self.change_reviews.is_some();
        let worktree = if let Some(view) = self.change_reviews.as_ref() {
            view.read(cx).target_worktree_for_review()
        } else {
            self.selected.clone()
        };
        let Some(worktree) = worktree else {
            if from_overlay {
                self.say("Select a worktree to show its last change review.".to_owned(), cx);
            }
            return;
        };
        if tempest_core::hosts::is_host_path(&worktree) {
            return self.say(
                "Change review is not available for a folder on another machine yet.".to_owned(),
                cx,
            );
        }
        let paths = self.core.read(cx).paths.clone();
        let candidates: Vec<String> = if from_overlay {
            self.core
                .read(cx)
                .worktrees
                .values()
                .flatten()
                .filter(|w| !tempest_core::hosts::is_host_path(&w.path))
                .map(|w| w.path.clone())
                .collect()
        } else {
            Vec::new()
        };
        cx.spawn_in(window, async move |this, cx| {
            let lookup = (paths.clone(), worktree.clone());
            let found = cx
                .background_executor()
                .spawn(async move {
                    let report = page::latest_report(&lookup.0, &lookup.1)?;
                    let id = report.id.clone();
                    if from_overlay {
                        let reg = candidates.into_iter().find(|cand| {
                            tempest_core::change_review::progress::same_worktree(cand, &lookup.1)
                        });
                        match reg {
                            Some(reg) => {
                                Some((id, page::save_page(&lookup.0, &report).map(|f| (Some(reg), f))))
                            }
                            None => Some((
                                id,
                                Err(format!(
                                    "Cannot open Markdown tab: worktree {} is no longer registered in Tempest.",
                                    Self::worktree_name(&lookup.1)
                                )),
                            )),
                        }
                    } else {
                        Some((id, page::save_page(&lookup.0, &report).map(|f| (None, f))))
                    }
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match found {
                Some((id, Ok((Some(reg), file)))) => {
                    let file_str = file.to_string_lossy().into_owned();
                    let wt_for_stats = reg.clone();
                    this.run_in_worktree_window(reg, window, cx, move |app, window, cx| {
                        app.open_in_viewer(&file_str, window, cx);
                        app.record_change_review_page_opened(&wt_for_stats, &id, "show_last", cx);
                    });
                }
                Some((id, Ok((None, file))))
                    if this.selected.as_deref() == Some(worktree.as_str()) =>
                {
                    this.open_in_viewer(&file.to_string_lossy(), window, cx);
                    this.record_change_review_page_opened(&worktree, &id, "show_last", cx);
                }
                Some((_, Ok(_))) => {}
                Some((_, Err(error))) => this.say(error, cx),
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

    fn record_change_review_page_opened(
        &self,
        worktree: &str,
        review_id: &str,
        source: &'static str,
        cx: &mut Context<Self>,
    ) {
        let core = self.core.read(cx);
        if !core.config.review_telemetry_enabled() {
            return;
        }
        let paths = core.paths.clone();
        let event = ReviewTelemetryEvent::ChangeReviewPageOpened {
            worktree: worktree.to_owned(),
            review_id: review_id.to_owned(),
            source: source.to_owned(),
            ts_ms: now_ms(),
        };
        cx.background_executor()
            .spawn(async move {
                let _ = review_stats::append_telemetry(&paths, &event);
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
        let notice = view.read_with(cx, |app, _| app.notice.clone_text().unwrap());
        assert!(notice.contains("nothing to review"), "{notice}");

        // One that finished is summed up and opened beside the work.
        let done = report("cr-app-1", &scratch.worktree, &["fix", "ask", "withheld"]);
        save_report(&paths, &done).unwrap();
        view.update_in(cx, |app, window, cx| {
            app.change_review_finished(&paths, &scratch.worktree, Ok(done), window, cx);
        });
        let notice = view.read_with(cx, |app, _| app.notice.clone_text().unwrap());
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
        let notice = view.read_with(cx, |app, _| app.notice.clone_text().unwrap());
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

        // Opening an explicit older active review id selects THAT run, not a newer one.
        save_progress(
            &paths,
            &ReviewProgress {
                id: "cr-sidebar-newer".to_owned(),
                worktree: scratch.worktree.clone(),
                pid: std::process::id(),
                started_at_ms: now.saturating_sub(1_000),
                updated_at_ms: now,
                stage: ReviewStage::Reviewing,
                invoked_by: Some("mcp".to_owned()),
                base_name: Some("main".to_owned()),
                files_changed: 1,
                additions: 1,
                deletions: 0,
                reviewers: Vec::new(),
                check_total: 0,
                check_completed: 0,
                findings_so_far: 0,
                detail: None,
            },
        )
        .unwrap();
        view.update_in(cx, |app, window, cx| {
            app.close_change_reviews(window, cx);
            app.open_change_reviews(
                Some(scratch.worktree.clone()),
                Some("cr-sidebar-run".to_owned()),
                window,
                cx,
            );
        });
        eventually(cx, "explicit active review id stays selected after async load", |cx| {
            view.read_with(cx, |app, cx| {
                app.change_reviews.as_ref().is_some_and(|v| {
                    v.read(cx).active_count() == 2
                        && v.read(cx).selected_active_id() == Some("cr-sidebar-run")
                })
            })
        });

        // OpenCurrentFile refuses paths escaping the reviewed worktree.
        view.update_in(cx, |app, window, cx| {
            app.open_change_review_live_file(&scratch.worktree, "/etc/hosts", Some(1), window, cx);
        });
        let notice = view.read_with(cx, |app, _| app.notice.clone_text().unwrap_or_default());
        assert!(notice.contains("outside the reviewed worktree"), "{notice}");

        // OpenWorktree refuses unregistered/archived worktrees instead of selecting them.
        let before = view.read_with(cx, |app, _| app.selected.clone());
        view.update_in(cx, |app, window, cx| {
            app.open_change_review_worktree("/nonexistent/archived-wt", window, cx);
        });
        eventually(cx, "archived worktree is rejected with notice", |cx| {
            view.read_with(cx, |app, _| {
                app.notice.as_deref().is_some_and(|n| n.contains("no longer registered"))
            })
        });
        assert_eq!(view.read_with(cx, |app, _| app.selected.clone()), before);
    }

    #[gpui_kit::test]
    fn right_panel_change_reviews_summary_links_to_worktree_review(cx: &mut TestAppContext) {
        use gpui_kit::Modifiers;
        use tempest_core::change_review::progress::{
            ReviewProgress, ReviewStage, ReviewerTaskProgress, TaskState, save_progress,
        };

        let (scratch, view, cx) = app_on_repo(cx);
        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());

        // Save two completed reviews for the current worktree (including one recorded
        // via its canonicalized path, matching real `git rev-parse --show-toplevel` output)
        // plus a newer review for another worktree.
        let canonical_wt =
            std::fs::canonicalize(&scratch.worktree).unwrap().to_string_lossy().into_owned();
        let mut older = report("cr-summary-old", &canonical_wt, &[]);
        older.created_at_ms = 100;
        save_report(&paths, &older).unwrap();

        let mut newer = report("cr-summary-new", &canonical_wt, &["fix", "ask"]);
        newer.created_at_ms = 200;
        newer.invoked_by = Some("mcp".to_owned());
        save_report(&paths, &newer).unwrap();

        let mut other = report("cr-other-newest", "/tmp/another-worktree", &["fix"]);
        other.created_at_ms = 500;
        save_report(&paths, &other).unwrap();

        // Show the right-hand Session panel and refresh it.
        view.update_in(cx, |app, window, cx| {
            if !app.session_panel_visible {
                app.run_command("session-panel.toggle", window, cx);
            }
            app.sync_session_panel(window, cx);
            if let Some(panel) = app.session_panel.clone() {
                panel.update(cx, |panel, cx| panel.refresh_now(cx));
            }
        });
        eventually(cx, "right panel renders Change Reviews summary link", |cx| {
            cx.debug_bounds("panel-change-review-summary").is_some()
        });

        // Clicking "Change Reviews" in the right panel opens the Change Reviews screen
        // scoped to this worktree with its latest completed review selected.
        let summary_at = cx.debug_bounds("panel-change-review-summary").unwrap().center();
        cx.simulate_click(summary_at, Modifiers::default());
        eventually(cx, "clicking Change Reviews opens this worktree's latest report", |cx| {
            view.read_with(cx, |app, cx| {
                app.change_reviews.as_ref().is_some_and(|v| {
                    let v = v.read(cx);
                    v.selected_worktree() == Some(canonical_wt.as_str())
                        && v.report_count() == 2
                        && v.selected_report_id() == Some("cr-summary-new")
                })
            })
        });

        // When both an in-progress review and past reviews exist for the worktree,
        // the summary row still links directly to the latest completed review while
        // the active card links to the in-progress review.
        let now = tempest_core::time::now_ms();
        save_progress(
            &paths,
            &ReviewProgress {
                id: "cr-active-alongside".to_owned(),
                worktree: canonical_wt,
                pid: std::process::id(),
                started_at_ms: now.saturating_sub(5_000),
                updated_at_ms: now,
                stage: ReviewStage::Reviewing,
                invoked_by: Some("mcp".to_owned()),
                base_name: Some("main".to_owned()),
                files_changed: 1,
                additions: 5,
                deletions: 1,
                reviewers: vec![ReviewerTaskProgress {
                    label: "Claude".to_owned(),
                    state: TaskState::Running,
                    reported: 0,
                    error: None,
                }],
                check_total: 0,
                check_completed: 0,
                findings_so_far: 0,
                detail: None,
            },
        )
        .unwrap();

        view.update_in(cx, |app, window, cx| {
            app.close_change_reviews(window, cx);
            app.sync_session_panel(window, cx);
            if let Some(panel) = app.session_panel.clone() {
                panel.update(cx, |panel, cx| panel.refresh_now(cx));
            }
        });
        eventually(cx, "both active card and summary row are visible", |cx| {
            cx.debug_bounds("panel-change-review-active").is_some()
                && cx.debug_bounds("panel-change-review-summary").is_some()
        });

        let summary_at = cx.debug_bounds("panel-change-review-summary").unwrap().center();
        cx.simulate_click(summary_at, Modifiers::default());
        eventually(
            cx,
            "clicking Change Reviews summary opens latest report even while another runs",
            |cx| {
                view.read_with(cx, |app, cx| {
                    app.change_reviews.as_ref().is_some_and(|v| {
                        let v = v.read(cx);
                        v.active_count() == 1
                            && v.report_count() == 2
                            && v.selected_report_id() == Some("cr-summary-new")
                    })
                })
            },
        );

        view.update_in(cx, |app, window, cx| {
            app.close_change_reviews(window, cx);
        });
        eventually(cx, "active card visible again after closing overlay", |cx| {
            cx.debug_bounds("panel-change-review-active").is_some()
        });

        let active_at = cx.debug_bounds("panel-change-review-active").unwrap().center();
        cx.simulate_click(active_at, Modifiers::default());
        eventually(cx, "clicking active card opens the in-progress review", |cx| {
            view.read_with(cx, |app, cx| {
                app.change_reviews.as_ref().is_some_and(|v| {
                    let v = v.read(cx);
                    v.active_count() == 1 && v.selected_active_id() == Some("cr-active-alongside")
                })
            })
        });
    }
}
