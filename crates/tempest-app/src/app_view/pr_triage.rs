//! PR Triage wiring inside [`AppView`]: opens/closes the full-window PR Triage
//! screen, persists Setup changes into `config.json`, and hands off
//! "Open in PR Review" directly to [`crate::pr_review_view::PrReviewView`].

use gpui_kit::prelude::*;
use gpui_kit::{Context, Focusable, Window};

use super::AppView;
use crate::pr_triage_view::{PrTriageEvent, PrTriageView};

/// Commands that leave PR Triage open because they do not reveal anything
/// behind the overlay.
pub(super) fn keeps_pr_triage(command_id: &str) -> bool {
    matches!(
        command_id,
        "pr-triage"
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

impl AppView {
    /// Toggle the PR Triage overlay.
    pub(super) fn toggle_pr_triage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = !self.pr_triage_open;
        self.set_pr_triage_open(next, window, cx);
    }

    /// Show PR Triage over the window, or put it away and return to the
    /// worktree behind it.
    pub(super) fn set_pr_triage_open(
        &mut self,
        open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pr_triage_open == open {
            return;
        }
        self.pr_triage_open = open;
        if open {
            // Mutually exclusive with all other full-window overlays.
            self.set_pr_review_open(false, window, cx);
            self.refocus = false;
            self.fan_out_view = None;
            self.managing = None;
            self.scheduled_work = None;
            self.claude_cloud = None;
            self.change_reviews = None;
            self.architecture = None;
            self.focus.focus(window, cx);
        } else {
            self.refocus = true;
        }
        cx.notify();
    }

    /// Create the PR Triage view lazily when first shown and keep its config
    /// synchronized with `AppCore`.
    pub(super) fn sync_pr_triage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.pr_triage_open {
            self.pr_triage_shown = false;
            return;
        }
        let newly_shown = !std::mem::replace(&mut self.pr_triage_shown, true);
        match &self.pr_triage {
            Some(view) => {
                let config = self.core.read(cx).config.clone();
                view.update(cx, |view, cx| {
                    view.set_config(&config, window, cx);
                    if newly_shown {
                        view.shown(cx);
                    }
                });
                if newly_shown {
                    view.focus_handle(cx).focus(window, cx);
                }
            }
            None => {
                let (tools, paths, config) = {
                    let core = self.core.read(cx);
                    (core.pr_tools(), core.paths.clone(), core.config.clone())
                };
                let view = cx.new(|cx| PrTriageView::new(tools, paths, config, window, cx));
                cx.subscribe_in(&view, window, |this, _, event: &PrTriageEvent, window, cx| {
                    match event {
                        PrTriageEvent::OpenInPrReview(pr) => {
                            this.pending_review_summary = Some(pr.clone());
                            this.set_pr_review_open(true, window, cx);
                        }
                        PrTriageEvent::OpenPrReview => {
                            this.set_pr_review_open(true, window, cx);
                        }
                        PrTriageEvent::OpenUrl(url) => {
                            if this.current_pane(cx).is_some() {
                                this.set_pr_triage_open(false, window, cx);
                            }
                            this.open_in_browser_tab(&url.clone(), window, cx);
                        }
                        PrTriageEvent::OpenExternally(url) => {
                            if let Some(safe) = tempest_core::pr::checks::safe_http_url(url) {
                                cx.open_url(safe);
                            }
                        }
                        PrTriageEvent::SaveConfig(triage_cfg) => {
                            let next = triage_cfg.clone().normalized();
                            this.change_config(
                                move |config| {
                                    config.pr_triage = next;
                                },
                                cx,
                            );
                        }
                        PrTriageEvent::SetRecentOnly(on) => {
                            let on = *on;
                            this.change_config(
                                move |config| {
                                    config.pr_review_recent_only = Some(on);
                                },
                                cx,
                            );
                        }
                        PrTriageEvent::Close => {
                            this.set_pr_triage_open(false, window, cx);
                        }
                    }
                })
                .detach();
                if newly_shown {
                    view.update(cx, |view, cx| view.shown(cx));
                    view.focus_handle(cx).focus(window, cx);
                }
                self.pr_triage = Some(view);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use gpui_kit::{Modifiers, TestAppContext};
    use tempest_core::config::AppConfig;
    use tempest_core::pr::review::{ChecksRollup, ListedPr, Mergeable};
    use tempest_core::pr::triage::{
        PrTriageConfig, TRIAGE_SCHEMA_VERSION, TriageClassification, TriageFacts, TriagePr,
        TriageSource, TriageVerdict,
    };
    use tempest_core::pr::understanding::ReviewAgentKind;

    use crate::app_view::test_support::{app_on_repo, eventually};
    use crate::pr_triage_view::{EntryStatus, TriageEntry};

    fn make_stub_gh(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let gh = dir.join("gh");
        let log = dir.join("gh.log");
        let script = format!(
            r#"#!/bin/sh
printf '%s|' "$@" >> '{0}'
echo >> '{0}'
case "$1 $2" in
"search prs") echo '[]' ;;
"api user") echo 'reviewer' ;;
"api graphql") echo '{{"data":{{}}}}' ;;
"api --method") cat >/dev/null; echo '{{}}' ;;
"pr review") exit 0 ;;
"pr view")
  case "$*" in
    *"headRefOid"*) echo '{{"headRefOid":"abcdef1234567890"}}' ;;
    *) echo '{{"number":102,"title":"Refactor DB schema","body":"Adds column","url":"https://github.com/acme/web/pull/102","state":"OPEN","isDraft":false,"author":{{"login":"carol"}},"createdAt":"2026-12-09T10:00:00Z","updatedAt":"2026-12-09T12:00:00Z","headRefName":"schema-update","baseRefName":"main","headRefOid":"deadbeef","isCrossRepository":false,"additions":45,"deletions":12,"changedFiles":3,"mergeable":"MERGEABLE","reviewDecision":null,"reviewRequests":[],"latestReviews":[],"statusCheckRollup":[],"labels":[]}}' ;;
  esac
  ;;
"pr diff") echo '' ;;
esac
"#,
            log.display()
        );
        std::fs::write(&gh, script).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        (gh, log)
    }

    fn sample_entry(
        number: u64,
        title: &str,
        classification: TriageClassification,
        summary: &str,
        setup_hash: &str,
    ) -> TriageEntry {
        TriageEntry {
            item: TriagePr {
                pr: ListedPr {
                    owner: "acme".to_owned(),
                    repo: "web".to_owned(),
                    number,
                    title: title.to_owned(),
                    url: format!("https://github.com/acme/web/pull/{number}"),
                    author: "alice".to_owned(),
                    is_draft: false,
                    created_at: "2026-12-09T10:00:00Z".to_owned(),
                    updated_at: "2026-12-09T12:00:00Z".to_owned(),
                },
                sources: vec![TriageSource::ReviewRequested],
            },
            meta: None,
            detail_state: None,
            status: EntryStatus::Classified(Box::new(TriageVerdict {
                schema_version: TRIAGE_SCHEMA_VERSION,
                owner: "acme".to_owned(),
                repo: "web".to_owned(),
                number,
                head_oid: "abcdef1234567890".to_owned(),
                content_hash: "0011223344556677".to_owned(),
                setup_hash: setup_hash.to_owned(),
                agent: ReviewAgentKind::Claude,
                generated_at_ms: 1_000,
                classification,
                summary: summary.to_owned(),
                reasons: vec!["Within billing UI".to_owned()],
                touches_data_models_or_infra: classification
                    == TriageClassification::NeedsHumanReview,
                within_area_of_responsibility: true,
                contained: classification == TriageClassification::Straightforward,
                overridden_to_human_review: false,
                facts: TriageFacts {
                    files_changed: 1,
                    non_mechanical_files: 1,
                    additions: 10,
                    deletions: 2,
                    logic_lines: 12,
                    mechanical_lines: 0,
                    pure_moved_lines: 0,
                    attention_cues: Vec::new(),
                    data_model_or_infra_files: Vec::new(),
                    checks: ChecksRollup::Passing,
                    mergeable: Mergeable::Mergeable,
                    is_draft: false,
                    already_approved_by_viewer: false,
                    diff_truncated: false,
                },
            })),
            version: 0,
            approving: false,
            approved_now: false,
            force_refresh: false,
        }
    }

    #[gpui_kit::test]
    fn pr_triage_opens_closes_and_is_mutually_exclusive_with_pr_review(cx: &mut TestAppContext) {
        let gh_dir = tempfile::tempdir().unwrap();
        let (gh, _log) = make_stub_gh(gh_dir.path());
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.gh_path = Some(gh.to_string_lossy().into_owned());
            });
        });

        let tabs_before =
            view.read_with(cx, |app, cx| app.current_pane(cx).map(|p| p.tabs.len()).unwrap_or(0));

        // Open PR Triage via command.
        view.update_in(cx, |app, window, cx| app.run_command("pr-triage", window, cx));
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(app.pr_triage_open);
            assert!(!app.pr_review_open);
            assert!(app.is_window_covered());
        });

        // Opening PR Review dismisses PR Triage.
        view.update_in(cx, |app, window, cx| app.run_command("dashboard-view", window, cx));
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(app.pr_review_open);
            assert!(!app.pr_triage_open);
        });

        // Opening PR Triage again dismisses PR Review.
        view.update_in(cx, |app, window, cx| app.run_command("pr-triage", window, cx));
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(app.pr_triage_open);
            assert!(!app.pr_review_open);
        });

        // ⌘W closes PR Triage without closing the hidden tab behind it.
        view.update_in(cx, |app, window, cx| app.run_command("close-tab", window, cx));
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert!(!app.pr_triage_open);
            assert!(!app.is_window_covered());
            let tabs_after = app.current_pane(cx).map(|p| p.tabs.len()).unwrap_or(0);
            assert_eq!(tabs_after, tabs_before);
        });
    }

    #[gpui_kit::test]
    fn pr_triage_setup_approve_and_open_in_pr_review_work_end_to_end(cx: &mut TestAppContext) {
        let gh_dir = tempfile::tempdir().unwrap();
        let (gh, log) = make_stub_gh(gh_dir.path());
        let (scratch, view, cx) = app_on_repo(cx);
        let paths = tempest_core::config::Paths::new(&scratch.config);

        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.gh_path = Some(gh.to_string_lossy().into_owned());
            });
        });

        // Open PR Triage and wait for initial stubbed list fetch to finish.
        view.update_in(cx, |app, window, cx| app.run_command("pr-triage", window, cx));
        eventually(cx, "pr triage view created", |cx| {
            view.read_with(cx, |app, _| app.pr_triage.is_some())
        });
        cx.run_until_parked();

        // Save Setup and verify config.json persists areaOfResponsibility.
        let triage_entity = view.read_with(cx, |app, _| app.pr_triage.clone().unwrap());
        triage_entity.update_in(cx, |triage, window, cx| {
            triage.test_save_setup("apps/web/billing/", "Flag SQL changes", window, cx);
        });
        eventually(cx, "prTriage persisted to config.json", |_| {
            let loaded = AppConfig::load(&paths);
            loaded
                .pr_triage
                .as_ref()
                .is_some_and(|t| t.area_of_responsibility == "apps/web/billing/")
        });

        let setup_hash = PrTriageConfig {
            area_of_responsibility: "apps/web/billing/".to_owned(),
            extra_criteria: Some("Flag SQL changes".to_owned()),
            ..Default::default()
        }
        .setup_hash();

        // Seed one Straightforward PR and one NeedsHumanReview PR.
        triage_entity.update(cx, |triage, cx| {
            triage.set_test_entries(
                vec![
                    sample_entry(
                        101,
                        "Format negative currency in billing",
                        TriageClassification::Straightforward,
                        "Contained 3-line formatting tweak inside apps/web/billing/.",
                        &setup_hash,
                    ),
                    sample_entry(
                        102,
                        "Add tax column to invoices table",
                        TriageClassification::NeedsHumanReview,
                        "Modifies existing database schema in db/migrations/.",
                        &setup_hash,
                    ),
                ],
                Some("reviewer".to_owned()),
                cx,
            );
        });
        cx.run_until_parked();

        // Click Approve on PR #101.
        let approve_bounds = cx
            .debug_bounds("triage-approve-acme-web-101")
            .expect("Approve button for PR #101 should be rendered");
        cx.simulate_click(approve_bounds.center(), Modifiers::default());
        eventually(cx, "PR #101 marked approved", |cx| {
            triage_entity.read_with(cx, |triage, _| {
                triage.entries().iter().any(|e| e.item.pr.number == 101 && e.approved_now)
            })
        });
        let logged = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            logged.contains("repos/acme/web/pulls/101/reviews"),
            "expected commit-pinned GitHub review API approval call in log, got:\n{logged}"
        );

        // Click Open in PR Review on PR #102.
        let review_bounds = cx
            .debug_bounds("triage-review-acme-web-102")
            .expect("Open in PR Review button for PR #102 should be rendered");
        cx.simulate_click(review_bounds.center(), Modifiers::default());
        eventually(cx, "switched to PR Review with PR #102 selected", |cx| {
            view.read_with(cx, |app, cx| {
                !app.pr_triage_open
                    && app.pr_review_open
                    && app.pr_review.as_ref().is_some_and(|rv| {
                        rv.read(cx).selected_pr()
                            == Some(&("acme".to_owned(), "web".to_owned(), 102))
                    })
            })
        });
    }
}
