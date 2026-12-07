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

use gpui_kit::{Context, Window};
use tempest_core::change_review::{ReviewReport, Tier, page};
use tempest_core::config::Paths;
use tempest_core::review_stats::{self, ReviewSource, ReviewTelemetryEvent};
use tempest_core::time::now_ms;

use super::AppView;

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

    /// Start a review of the selected worktree's change.
    pub(super) fn review_changes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(worktree) = self.selected.clone() else {
            return self.say("Select a worktree to review its changes.".to_owned(), cx);
        };
        let name = Self::worktree_name(&worktree);
        if !REVIEWING.lock().is_ok_and(|mut running| running.insert(worktree.clone())) {
            return self.say(format!("A change review of {name} is already running."), cx);
        }
        self.say(
            format!("Reviewing the changes in {name}. This takes a few minutes; the report opens when it is done."),
            cx,
        );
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
        let name = Self::worktree_name(worktree);
        let report = match reviewed {
            Ok(report) => report,
            Err(error) => {
                return self.say(format!("Change review of {name}: {error}"), cx);
            }
        };
        let mut notice = outcome(&name, &report);
        match page::save_page(paths, &report) {
            Ok(file) if self.selected.as_deref() == Some(worktree) => {
                self.open_in_viewer(&file.to_string_lossy(), window, cx);
                self.record_change_review_page_opened(worktree, &report.id, "finished", cx);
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
                    let id = report.id.clone();
                    Some((id, page::save_page(&lookup.0, &report)))
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match found {
                Some((id, Ok(file))) if this.selected.as_deref() == Some(worktree.as_str()) => {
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
}
