//! The Auto-Review tab and status indicators inside [`PrReviewView`].
//!
//! Displays automatic and manual Tempest review runs for the selected pull
//! request, lets the user inspect, select (including "ask human" findings),
//! edit, and approve comments before posting them to GitHub, and offers
//! manual **Fresh Review** and **Re-review** triggers.

use std::collections::{HashMap, HashSet};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::component::{Disableable as _, Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, Entity, Hsla, ScrollHandle, SharedString, Window, div, px};
use tempest_core::change_review::{Severity, Tier, page};
use tempest_core::pr::auto_review::{
    self, AutoReviewMode, AutoReviewPrKey, AutoReviewPrMeta, AutoReviewPrRecord,
    AutoReviewRequestMode, AutoReviewRun, AutoReviewTrigger, DraftReviewComment, Eligibility,
    PrAutoReviewConfig,
};
use tempest_core::pr::review::{Detail, ReviewEvent};
use tempest_core::time::now_ms;

use super::{Page, PrReviewEvent, PrReviewView, chrome};
use tempest_ui::theme;

/// Live metadata about an auto-review currently running in the background.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InProgressReviewInfo {
    pub pr_title: String,
    pub mode: AutoReviewRequestMode,
    pub trigger: AutoReviewTrigger,
    pub started_at_ms: u64,
    pub stage: String,
}

/// Process-wide PR Auto-Review state pushed from `AppCore` to open `PrReviewView`s.
#[derive(Clone, Debug, Default)]
pub struct PrAutoReviewSnapshot {
    pub config: PrAutoReviewConfig,
    pub records: HashMap<AutoReviewPrKey, AutoReviewPrRecord>,
    pub in_progress: HashMap<AutoReviewPrKey, InProgressReviewInfo>,
    pub eligibility: HashMap<AutoReviewPrKey, Eligibility>,
    pub last_errors: HashMap<AutoReviewPrKey, String>,
    pub posting: HashSet<AutoReviewPrKey>,
}

/// Per-view UI state for the Auto-Review tab inside [`PrReviewView`].
pub(super) struct AutoReviewPanelState {
    pub snapshot: PrAutoReviewSnapshot,
    pub scroll: ScrollHandle,
    /// Selected run ID per PR (defaults to latest run when absent).
    pub selected_run: HashMap<AutoReviewPrKey, String>,
    /// Inline comment editor currently open: `(run_id, finding_id, textarea)`.
    pub editing_comment: Option<(String, String, Entity<TextareaState>)>,
    /// Editable overall summary box at the bottom of the Auto-Review tab.
    pub summary_input: Entity<TextareaState>,
    /// Which `(pr_key, run_id)` `summary_input` was last synced from.
    pub summary_synced_for: Option<(AutoReviewPrKey, String)>,
    /// Whether the secondary follow-ups & withheld notes section is expanded.
    pub show_notes: bool,
}

impl AutoReviewPanelState {
    pub fn new(window: &mut Window, cx: &mut Context<PrReviewView>) -> Self {
        let summary_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Optional overall review summary posted with selected comments…")
                .rows(2)
        });
        Self {
            snapshot: PrAutoReviewSnapshot::default(),
            scroll: ScrollHandle::new(),
            selected_run: HashMap::new(),
            editing_comment: None,
            summary_input,
            summary_synced_for: None,
            show_notes: false,
        }
    }
}

impl PrReviewView {
    /// Update the PR Auto-Review snapshot pushed from `AppCore`.
    pub fn set_auto_review_snapshot(
        &mut self,
        snapshot: PrAutoReviewSnapshot,
        cx: &mut Context<Self>,
    ) {
        self.auto_review.snapshot = snapshot;
        self.sync_auto_review_summary_if_needed(cx);
        cx.notify();
    }

    /// Surface a toast message in PR Review (used after posting auto-review comments).
    pub fn show_auto_review_toast(
        &mut self,
        message: impl Into<String>,
        error: bool,
        cx: &mut Context<Self>,
    ) {
        self.show_toast(message, error, cx);
    }

    /// Reload PR detail and review threads if the posted PR is currently selected.
    pub fn refresh_after_auto_review_post(
        &mut self,
        owner: &str,
        repo: &str,
        number: u64,
        cx: &mut Context<Self>,
    ) {
        if let Some((o, r, n)) = &self.selected
            && o.eq_ignore_ascii_case(owner)
            && r.eq_ignore_ascii_case(repo)
            && *n == number
        {
            self.load_detail(cx);
            self.load_threads(cx);
        }
    }

    pub(super) fn sync_auto_review_summary_if_needed(&mut self, cx: &mut Context<Self>) {
        let Some((owner, repo, number)) = self.selected.clone() else {
            return;
        };
        let key = auto_review::pr_key(&owner, &repo, number);
        let Some(run) = self.active_auto_review_run(&key).cloned() else {
            return;
        };
        let target = (key, run.id.clone());
        if self.auto_review.summary_synced_for.as_ref() == Some(&target) {
            return;
        }
        self.auto_review.summary_synced_for = Some(target);
        let text = run.summary.clone();
        let window = self.window;
        let summary_input = self.auto_review.summary_input.clone();
        cx.defer(move |cx| {
            let _ = window.update(cx, |_, window, cx| {
                summary_input.update(cx, |input, cx| input.set_value(text, window, cx));
            });
        });
    }

    pub(super) fn active_auto_review_run(&self, key: &AutoReviewPrKey) -> Option<&AutoReviewRun> {
        let record = self.auto_review.snapshot.records.get(key)?;
        if let Some(selected_id) = self.auto_review.selected_run.get(key)
            && let Some(found) = record.runs.iter().find(|r| &r.id == selected_id)
        {
            return Some(found);
        }
        record.latest_run()
    }

    /// Compact badge shown on each PR row in the PR Review sidebar indicating
    /// the number of times auto-review has run and the number of findings the
    /// last review found.
    pub(super) fn render_auto_review_sidebar_pill(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
    ) -> Option<AnyElement> {
        let key = auto_review::pr_key(owner, repo, number);
        let badge = |selector: String, text: String, color: Hsla| {
            div()
                .id(SharedString::from(selector.clone()))
                .debug_selector(move || selector.clone())
                .px_1()
                .rounded_sm()
                .bg(color.opacity(0.14))
                .text_size(px(10.))
                .text_color(color)
                .child(text)
                .into_any_element()
        };

        if let Some(running) = self.auto_review.snapshot.in_progress.get(&key) {
            let label = if running.stage.is_empty() {
                "Auto: reviewing…".to_owned()
            } else {
                format!("Auto: {}", running.stage)
            };
            return Some(badge(
                format!("review-pr-auto-{owner}/{repo}#{number}"),
                label,
                theme::yellow(),
            ));
        }
        if let Some(record) = self.auto_review.snapshot.records.get(&key)
            && let Some(latest) = record.latest_run()
        {
            let runs = record.run_count();
            let findings = latest.total_findings();
            let color = if findings == 0 { theme::green() } else { theme::mauve() };
            let findings_word = if findings == 1 { "finding" } else { "findings" };
            let text = format!("Auto ×{runs} · {findings} {findings_word}");
            return Some(badge(format!("review-pr-auto-{owner}/{repo}#{number}"), text, color));
        }
        if self.auto_review.snapshot.last_errors.contains_key(&key) {
            return Some(badge(
                format!("review-pr-auto-{owner}/{repo}#{number}"),
                "Auto: failed".to_owned(),
                theme::red(),
            ));
        }
        None
    }

    /// Status item shown in the PR detail header triage strip indicating runs
    /// and findings from the last auto-review. Clicking opens the Auto-Review tab.
    pub(super) fn render_auto_review_header_status(
        &self,
        detail: &Detail,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let key = auto_review::pr_key(&detail.owner, &detail.repo, detail.number);
        if let Some(running) = self.auto_review.snapshot.in_progress.get(&key) {
            let label = format!("Auto-reviewing ({})", running.stage);
            return Some(
                chrome::status_item("review-triage-auto", IconName::Bot, label, theme::yellow())
                    .cursor_pointer()
                    .hover(|s| s.text_color(theme::text()))
                    .on_click(cx.listener(|this, _, _, cx| this.show_page(Page::AutoReview, cx)))
                    .into_any_element(),
            );
        }
        let record = self.auto_review.snapshot.records.get(&key)?;
        let latest = record.latest_run()?;
        let runs = record.run_count();
        let findings = latest.total_findings();
        let findings_word = if findings == 1 { "finding" } else { "findings" };
        let label = format!("Auto ×{runs} · {findings} {findings_word}");
        let color = if findings == 0 { theme::green() } else { theme::mauve() };
        Some(
            chrome::status_item("review-triage-auto", IconName::Bot, label, color)
                .cursor_pointer()
                .hover(|s| s.text_color(theme::text()))
                .on_click(cx.listener(|this, _, _, cx| this.show_page(Page::AutoReview, cx)))
                .into_any_element(),
        )
    }

    /// Count badge shown on the `Auto-Review` tab in the PR Review tab bar.
    pub(super) fn auto_review_tab_badge(&self, detail: &Detail) -> Option<String> {
        let key = auto_review::pr_key(&detail.owner, &detail.repo, detail.number);
        if self.auto_review.snapshot.in_progress.contains_key(&key) {
            return Some("…".to_owned());
        }
        let record = self.auto_review.snapshot.records.get(&key)?;
        let latest = record.latest_run()?;
        Some(latest.total_findings().to_string())
    }

    /// Jump to a finding's file in the Changes tab.
    fn jump_to_auto_review_file(&mut self, path: &str, cx: &mut Context<Self>) {
        if let Some(Ok(shown)) = &self.diff
            && let Some(idx) = shown.files.iter().position(|f| f.path == path)
        {
            self.select_diff_file(idx, cx);
        }
        self.show_page(Page::Changes, cx);
    }

    /// Render the `Auto-Review` tab body for `detail`.
    pub(super) fn render_auto_review(&self, detail: &Detail, cx: &mut Context<Self>) -> AnyElement {
        let key = auto_review::pr_key(&detail.owner, &detail.repo, detail.number);
        let record = self.auto_review.snapshot.records.get(&key);
        let running = self.auto_review.snapshot.in_progress.get(&key);
        let last_error = self.auto_review.snapshot.last_errors.get(&key);
        let is_posting = self.auto_review.snapshot.posting.contains(&key);
        let active_run = self.active_auto_review_run(&key);
        let has_prior_runs = record.is_some_and(|r| !r.runs.is_empty());

        let (owner, repo, number) = (detail.owner.clone(), detail.repo.clone(), detail.number);

        // Compute live eligibility message so the user always knows why a PR
        // has or has not been automatically reviewed yet.
        let eligibility =
            self.auto_review.snapshot.eligibility.get(&key).cloned().unwrap_or_else(|| {
                let meta = AutoReviewPrMeta::from_detail(detail, detail.viewer_login.as_deref());
                auto_review::evaluate_eligibility(
                    &self.auto_review.snapshot.config,
                    &meta,
                    record,
                    running.is_some(),
                    None,
                    detail.viewer_login.as_deref(),
                    now_ms(),
                )
            });

        let summary_indicator = match record
            .and_then(|r| r.latest_run().map(|l| (r.run_count(), l)))
        {
            Some((runs, latest)) => {
                let run_word = if runs == 1 { "time" } else { "times" };
                let total = latest.total_findings();
                let finding_word = if total == 1 { "finding" } else { "findings" };
                format!(
                    "Auto-reviewed {runs} {run_word} · Last review found {total} {finding_word} ({} fix, {} ask human)",
                    latest.fix_count, latest.ask_count
                )
            }
            None => "Not auto-reviewed yet".to_owned(),
        };

        let mut action_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .p_3()
            .rounded_md()
            .bg(theme::surface0())
            .border_1()
            .border_color(theme::surface1())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .text_size(px(13.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .child(
                                Icon::new(IconName::Bot)
                                    .with_size(px(14.))
                                    .text_color(theme::blue()),
                            )
                            .child(summary_indicator),
                    )
                    .child(div().text_size(px(11.5)).text_color(theme::subtext()).child(
                        match &eligibility {
                            Eligibility::Eligible => {
                                "Eligible for automatic review on the next poll.".to_owned()
                            }
                            Eligibility::Ineligible(reason) => reason.summary(),
                        },
                    )),
            );

        let mut buttons = div().flex().items_center().gap_1p5();
        if let Some(info) = running {
            let (o, r, n) = (owner.clone(), repo.clone(), number);
            buttons = buttons
                .child(
                    div()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .bg(theme::yellow().opacity(0.14))
                        .text_size(px(11.5))
                        .text_color(theme::yellow())
                        .child(format!("{}…", info.stage)),
                )
                .child(
                    Button::new("auto-review-cancel")
                        .debug_selector(|| "auto-review-cancel".to_owned())
                        .small()
                        .danger()
                        .label("Cancel")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(PrReviewEvent::CancelAutoReview {
                                owner: o.clone(),
                                repo: r.clone(),
                                number: n,
                            });
                        })),
                );
        } else if has_prior_runs {
            let (o1, r1) = (owner.clone(), repo.clone());
            let (o2, r2) = (owner.clone(), repo.clone());
            buttons = buttons
                .child(
                    Button::new("auto-review-rereview")
                        .debug_selector(|| "auto-review-rereview".to_owned())
                        .small()
                        .primary()
                        .icon(IconName::RefreshCw)
                        .label("Re-review")
                        .tooltip("Incremental re-review: check prior findings and review only new commits")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(PrReviewEvent::StartAutoReview {
                                owner: o1.clone(),
                                repo: r1.clone(),
                                number,
                                mode: AutoReviewRequestMode::Rereview,
                            });
                        })),
                )
                .child(
                    Button::new("auto-review-fresh")
                        .debug_selector(|| "auto-review-fresh".to_owned())
                        .small()
                        .outline()
                        .icon(IconName::FileSearch)
                        .label("Fresh Review")
                        .tooltip("Run a brand-new full review over the entire pull request")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(PrReviewEvent::StartAutoReview {
                                owner: o2.clone(),
                                repo: r2.clone(),
                                number,
                                mode: AutoReviewRequestMode::Fresh,
                            });
                        })),
                );
        } else {
            let (o, r) = (owner.clone(), repo.clone());
            buttons = buttons.child(
                Button::new("auto-review-run-fresh")
                    .debug_selector(|| "auto-review-run-fresh".to_owned())
                    .small()
                    .primary()
                    .icon(IconName::Bot)
                    .label("Run Auto-Review")
                    .tooltip("Run Tempest review on this pull request now")
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(PrReviewEvent::StartAutoReview {
                            owner: o.clone(),
                            repo: r.clone(),
                            number,
                            mode: AutoReviewRequestMode::Fresh,
                        });
                    })),
            );
        }
        buttons = buttons.child(
            chrome::tool_button(
                "auto-review-open-settings",
                IconName::Settings,
                None,
                "Configure PR Auto-Review settings",
            )
            .on_click(cx.listener(|_, _, _, cx| {
                cx.emit(PrReviewEvent::OpenAutoReviewSettings);
            })),
        );
        action_row = action_row.child(buttons);

        let mut body = div().w_full().flex().flex_col().gap_3().p_4().child(action_row);

        if let Some(error) = last_error {
            body = body.child(
                div()
                    .p_2p5()
                    .rounded_md()
                    .bg(theme::red().opacity(0.12))
                    .border_1()
                    .border_color(theme::red().opacity(0.35))
                    .text_size(px(12.))
                    .text_color(theme::red())
                    .child(format!("Last auto-review failed: {error}")),
            );
        }

        // Run switcher when multiple runs exist for this PR.
        if let Some(rec) = record
            && rec.runs.len() > 1
        {
            let selected_id = active_run.map(|r| r.id.as_str());
            let mut switcher = div().flex().flex_wrap().items_center().gap_1().child(
                div().text_size(px(11.5)).text_color(theme::overlay()).mr_1().child("Runs:"),
            );
            for run in rec.runs.iter().rev() {
                let is_selected = selected_id == Some(run.id.as_str());
                let kind = match run.mode {
                    AutoReviewMode::Full => "Full",
                    AutoReviewMode::Rereview => "Re-review",
                };
                let label = format!(
                    "Run #{} · {kind} ({} {})",
                    run.run_number,
                    run.total_findings(),
                    if run.total_findings() == 1 { "finding" } else { "findings" }
                );
                let run_id = run.id.clone();
                let pr_k = key.clone();
                switcher = switcher.child(
                    chrome::seg_pill(
                        SharedString::from(format!("auto-review-run-{}", run.run_number)),
                        label,
                        is_selected,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.auto_review.selected_run.insert(pr_k.clone(), run_id.clone());
                        this.auto_review.editing_comment = None;
                        this.sync_auto_review_summary_if_needed(cx);
                        cx.notify();
                    })),
                );
            }
            body = body.child(switcher);
        }

        if let Some(run) = active_run {
            body = body.child(self.render_auto_review_run(detail, run, is_posting, cx));
        } else if running.is_none() {
            body = body.child(
                div()
                    .p_4()
                    .rounded_md()
                    .border_1()
                    .border_color(theme::surface0())
                    .text_size(px(12.5))
                    .text_color(theme::subtext())
                    .child(
                        "No auto-review has been run on this pull request yet. \
                         Eligible pull requests assigned directly to you are reviewed automatically \
                         after the cooldown period once checks finish and there are no conflicts or \
                         prior human change requests, or you can click Run Auto-Review above.",
                    ),
            );
        }

        div()
            .id("review-auto-review")
            .debug_selector(|| "review-auto-review".to_owned())
            .track_scroll(&self.auto_review.scroll)
            .size_full()
            .min_h_0()
            .overflow_y_scroll()
            .child(body)
            .into_any_element()
    }

    fn render_auto_review_run(
        &self,
        detail: &Detail,
        run: &AutoReviewRun,
        is_posting: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut container = div().flex().flex_col().gap_3();

        // Commit & round summary banner.
        let trigger_label = match run.trigger {
            AutoReviewTrigger::Automatic => "Automatic",
            AutoReviewTrigger::ManualFresh => "Manual (Fresh)",
            AutoReviewTrigger::ManualRereview => "Manual (Re-review)",
        };
        let mode_label = match run.mode {
            AutoReviewMode::Full => "Full review",
            AutoReviewMode::Rereview => "Incremental re-review",
        };
        let short_head = &run.head_oid[..run.head_oid.len().min(8)];
        let secs = run.duration_ms / 1000;
        let dur_label =
            if secs >= 60 { format!("{}m {}s", secs / 60, secs % 60) } else { format!("{secs}s") };

        let mut meta = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .text_size(px(11.5))
            .text_color(theme::subtext())
            .child(format!("Run #{} · {trigger_label} · {mode_label}", run.run_number))
            .child("·")
            .child(format!("Commit {short_head}"))
            .child("·")
            .child(format!("Took {dur_label}"));
        if let Some(round) = &run.round
            && !round.is_rereview()
            && let Some(because) = &round.full_because
        {
            meta = meta.child("·").child(format!("Whole PR reviewed ({because})"));
        } else if let Some(report) = &run.report
            && let Some(rt) = page::round_text(report)
        {
            meta = meta.child("·").child(rt);
        }
        container = container.child(meta);

        // Stale head warning if new commits arrived after this review.
        if !detail.head_ref_oid.is_empty()
            && !run.head_oid.is_empty()
            && !detail.head_ref_oid.eq_ignore_ascii_case(&run.head_oid)
        {
            container = container.child(
                div()
                    .p_2()
                    .rounded_md()
                    .bg(theme::yellow().opacity(0.12))
                    .border_1()
                    .border_color(theme::yellow().opacity(0.35))
                    .text_size(px(12.))
                    .text_color(theme::yellow())
                    .child(
                        "New commits have been pushed since this review ran. \
                         Use Re-review to check only the new edits or Fresh Review for a full pass.",
                    ),
            );
        }

        // Empty findings state.
        if run.draft_comments.is_empty() {
            let (o, r, n, run_id) =
                (detail.owner.clone(), detail.repo.clone(), detail.number, run.id.clone());
            container = container.child(
                div()
                    .p_3()
                    .rounded_md()
                    .bg(theme::green().opacity(0.10))
                    .border_1()
                    .border_color(theme::green().opacity(0.30))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_size(px(12.5))
                            .text_color(theme::green())
                            .child(Icon::new(IconName::CircleCheck).with_size(px(15.)))
                            .child("No defects found in this review."),
                    )
                    .child(
                        Button::new("auto-review-approve-clean")
                            .small()
                            .primary()
                            .label("Approve PR")
                            .disabled(is_posting)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let summary =
                                    this.auto_review.summary_input.read(cx).value().to_string();
                                cx.emit(PrReviewEvent::PostAutoReview {
                                    owner: o.clone(),
                                    repo: r.clone(),
                                    number: n,
                                    run_id: run_id.clone(),
                                    event: ReviewEvent::Approve,
                                    summary_body: summary,
                                });
                            })),
                    ),
            );
        } else {
            // Selection toolbar.
            let fix_items: Vec<&DraftReviewComment> =
                run.draft_comments.iter().filter(|c| c.tier == Tier::Fix).collect();
            let ask_items: Vec<&DraftReviewComment> =
                run.draft_comments.iter().filter(|c| c.tier == Tier::Ask).collect();

            let (o1, r1, id1) = (detail.owner.clone(), detail.repo.clone(), run.id.clone());
            let (o2, r2, id2) = (detail.owner.clone(), detail.repo.clone(), run.id.clone());
            let (o3, r3, id3) = (detail.owner.clone(), detail.repo.clone(), run.id.clone());
            let num = detail.number;

            let selection_bar = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_1p5()
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::subtext())
                        .child("Review and approve comments before posting:"),
                )
                .child(div().flex_1())
                .child(
                    Button::new("auto-review-select-fix")
                        .ghost()
                        .xsmall()
                        .label("Select Fix only")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(PrReviewEvent::SelectAutoReviewFindings {
                                owner: o1.clone(),
                                repo: r1.clone(),
                                number: num,
                                run_id: id1.clone(),
                                include_ask: false,
                                select: true,
                            });
                        })),
                )
                .child(
                    Button::new("auto-review-select-all")
                        .ghost()
                        .xsmall()
                        .label("Select all (incl. Ask)")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(PrReviewEvent::SelectAutoReviewFindings {
                                owner: o2.clone(),
                                repo: r2.clone(),
                                number: num,
                                run_id: id2.clone(),
                                include_ask: true,
                                select: true,
                            });
                        })),
                )
                .child(
                    Button::new("auto-review-deselect-all")
                        .ghost()
                        .xsmall()
                        .label("Deselect all")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(PrReviewEvent::SelectAutoReviewFindings {
                                owner: o3.clone(),
                                repo: r3.clone(),
                                number: num,
                                run_id: id3.clone(),
                                include_ask: true,
                                select: false,
                            });
                        })),
                );
            container = container.child(selection_bar);

            if !fix_items.is_empty() {
                container = container.child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(theme::subtext())
                        .child(format!("RECOMMENDED COMMENTS ({})", fix_items.len())),
                );
                for item in fix_items {
                    container =
                        container.child(self.render_draft_comment_card(detail, run, item, cx));
                }
            }

            if !ask_items.is_empty() {
                container = container.child(
                    div()
                        .pt_1()
                        .text_size(px(11.5))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(theme::yellow())
                        .child(format!("ASK HUMAN — SELECT TO INCLUDE ({})", ask_items.len())),
                );
                for item in ask_items {
                    container =
                        container.child(self.render_draft_comment_card(detail, run, item, cx));
                }
            }

            // Approval & posting bar.
            container =
                container.child(self.render_auto_review_post_bar(detail, run, is_posting, cx));
        }

        // Already-posted history for this run.
        if !run.posted_reviews.is_empty() {
            let mut history = div().flex().flex_col().gap_1().pt_1();
            for posted in &run.posted_reviews {
                history = history.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .text_size(px(11.5))
                        .text_color(theme::green())
                        .child(Icon::new(IconName::CircleCheck).with_size(px(12.)))
                        .child(format!(
                            "Posted {} ({} {})",
                            posted.event,
                            posted.comment_count,
                            if posted.comment_count == 1 { "comment" } else { "comments" }
                        )),
                );
            }
            container = container.child(history);
        }

        // Secondary follow-ups & withheld summary.
        if run.follow_up_count > 0 || run.withheld_count > 0 || !run.notes.is_empty() {
            let summary_line =
                format!("{} follow-ups · {} withheld", run.follow_up_count, run.withheld_count);
            let mut footer = div()
                .pt_2()
                .border_t_1()
                .border_color(theme::surface0())
                .flex()
                .flex_col()
                .gap_1p5()
                .child(
                    div()
                        .id("auto-review-toggle-notes")
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_size(px(11.5))
                        .text_color(theme::overlay())
                        .hover(|s| s.text_color(theme::subtext()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.auto_review.show_notes = !this.auto_review.show_notes;
                            cx.notify();
                        }))
                        .child(
                            Icon::new(if self.auto_review.show_notes {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .with_size(px(12.)),
                        )
                        .child(summary_line),
                );
            if self.auto_review.show_notes {
                for note in &run.notes {
                    footer = footer.child(
                        div()
                            .pl_4()
                            .text_size(px(11.5))
                            .text_color(theme::overlay())
                            .child(format!("• {note}")),
                    );
                }
            }
            container = container.child(footer);
        }

        container.into_any_element()
    }

    fn render_draft_comment_card(
        &self,
        detail: &Detail,
        run: &AutoReviewRun,
        item: &DraftReviewComment,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_editing = self
            .auto_review
            .editing_comment
            .as_ref()
            .is_some_and(|(r, f, _)| r == &run.id && f == &item.finding_id);
        let sev_color = match item.severity {
            Severity::Blocker => theme::red(),
            Severity::Major => theme::yellow(),
            Severity::Minor | Severity::Nit => theme::overlay(),
        };
        let tier_label = if item.tier == Tier::Ask { "Ask human" } else { "Fix" };
        let tier_color = if item.tier == Tier::Ask { theme::yellow() } else { theme::blue() };
        let place =
            if item.line > 0 { format!("{}:{}", item.file, item.line) } else { item.file.clone() };
        let placement =
            if item.commentable_line.is_some() { "Inline comment" } else { "In review summary" };

        let (owner, repo, number) = (detail.owner.clone(), detail.repo.clone(), detail.number);
        let run_id = run.id.clone();
        let finding_id = item.finding_id.clone();
        let finding_id_for_edit = item.finding_id.clone();
        let run_id_for_edit = run.id.clone();
        let body_for_edit = item.body.clone();
        let jump_path = item.file.clone();
        let checkbox_selector = format!("auto-review-select-{}", item.finding_id);

        let header = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .child(
                div()
                    .id(SharedString::from(checkbox_selector.clone()))
                    .debug_selector(move || checkbox_selector.clone())
                    .child(
                        Checkbox::new(SharedString::from(format!(
                            "auto-review-cb-{}-{}",
                            run.id, item.finding_id
                        )))
                        .checked(item.selected && !item.posted)
                        .disabled(item.posted)
                        .on_click(cx.listener(
                            move |_, checked: &bool, _, cx| {
                                cx.emit(PrReviewEvent::ToggleAutoReviewFinding {
                                    owner: owner.clone(),
                                    repo: repo.clone(),
                                    number,
                                    run_id: run_id.clone(),
                                    finding_id: finding_id.clone(),
                                    selected: *checked,
                                });
                            },
                        )),
                    ),
            )
            .child(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .bg(tier_color.opacity(0.15))
                    .text_size(px(10.5))
                    .text_color(tier_color)
                    .child(tier_label),
            )
            .child(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .bg(sev_color.opacity(0.15))
                    .text_size(px(10.5))
                    .text_color(sev_color)
                    .child(item.severity.as_str()),
            )
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(theme::text())
                    .child(item.title.clone()),
            )
            .when(item.posted, |row| {
                row.child(
                    div()
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .bg(theme::green().opacity(0.16))
                        .text_size(px(10.5))
                        .text_color(theme::green())
                        .child("Posted"),
                )
            })
            .child(div().flex_1())
            .child(
                div()
                    .id(SharedString::from(format!("auto-review-jump-{}", item.finding_id)))
                    .cursor_pointer()
                    .text_size(px(11.))
                    .text_color(theme::blue())
                    .hover(|s| s.underline())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.jump_to_auto_review_file(&jump_path, cx);
                    }))
                    .child(place),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(theme::overlay())
                    .child(format!("· {placement}")),
            )
            .when(!item.posted && !is_editing, |row| {
                row.child(
                    Button::new(SharedString::from(format!(
                        "auto-review-edit-{}",
                        item.finding_id
                    )))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Pencil)
                    .label("Edit")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let initial = body_for_edit.clone();
                        let textarea = cx.new(|cx| {
                            let mut state = TextareaState::new(window, cx).rows(4);
                            state.set_value(initial, window, cx);
                            state
                        });
                        textarea.update(cx, |t, cx| t.focus(window, cx));
                        this.auto_review.editing_comment =
                            Some((run_id_for_edit.clone(), finding_id_for_edit.clone(), textarea));
                        cx.notify();
                    })),
                )
            });

        let mut card = div()
            .p_3()
            .rounded_md()
            .border_1()
            .border_color(if item.selected && !item.posted {
                theme::blue().opacity(0.45)
            } else {
                theme::surface1()
            })
            .bg(theme::mantle())
            .flex()
            .flex_col()
            .gap_2()
            .child(header);

        // Existing reviewer comment cross-reference callout.
        if let Some(existing) = &item.existing_reference {
            let resolved_suffix = if existing.is_resolved { " (resolved)" } else { "" };
            card = card.child(
                div()
                    .px_2p5()
                    .py_1p5()
                    .rounded_sm()
                    .bg(theme::mauve().opacity(0.12))
                    .border_l_2()
                    .border_color(theme::mauve())
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme::mauve())
                            .child(format!(
                                "Referenced @{}'s existing comment{resolved_suffix}",
                                existing.author
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::subtext())
                            .child(format!("“{}”", existing.excerpt)),
                    ),
            );
        }

        // For Ask Human findings, display quoted intent / ambiguity context.
        if item.tier == Tier::Ask
            && let Some(quote) = item.check_quote.as_deref().filter(|q| !q.is_empty())
        {
            let source_label = item
                .check_source
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| format!(" ({s})"))
                .unwrap_or_default();
            card = card.child(
                div()
                    .px_2p5()
                    .py_1p5()
                    .rounded_sm()
                    .bg(theme::yellow().opacity(0.10))
                    .border_l_2()
                    .border_color(theme::yellow())
                    .text_size(px(11.))
                    .text_color(theme::subtext())
                    .child(format!("Why Tempest asks first{source_label}: “{quote}”")),
            );
        }

        // Comment body (preview or inline editor).
        if is_editing
            && let Some((edit_run_id, edit_finding_id, textarea)) =
                self.auto_review.editing_comment.as_ref()
        {
            let (o, r, n) = (detail.owner.clone(), detail.repo.clone(), detail.number);
            let save_run_id = edit_run_id.clone();
            let save_finding_id = edit_finding_id.clone();
            let save_textarea = textarea.clone();
            card = card
                .child(
                    div()
                        .rounded_md()
                        .border_1()
                        .border_color(theme::blue())
                        .child(Textarea::new(textarea).appearance(false)),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap_1p5()
                        .child(
                            Button::new(SharedString::from(format!(
                                "auto-review-cancel-edit-{}",
                                item.finding_id
                            )))
                            .ghost()
                            .xsmall()
                            .label("Cancel")
                            .on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.auto_review.editing_comment = None;
                                    cx.notify();
                                },
                            )),
                        )
                        .child(
                            Button::new(SharedString::from(format!(
                                "auto-review-save-edit-{}",
                                item.finding_id
                            )))
                            .primary()
                            .xsmall()
                            .label("Save Comment")
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    let updated = save_textarea.read(cx).value().to_string();
                                    this.auto_review.editing_comment = None;
                                    cx.emit(PrReviewEvent::UpdateAutoReviewCommentBody {
                                        owner: o.clone(),
                                        repo: r.clone(),
                                        number: n,
                                        run_id: save_run_id.clone(),
                                        finding_id: save_finding_id.clone(),
                                        body: updated,
                                    });
                                    cx.notify();
                                },
                            )),
                        ),
                );
        } else {
            card = card.child(
                div().text_size(px(12.5)).text_color(theme::text()).child(item.body.clone()),
            );
        }

        card.into_any_element()
    }

    fn render_auto_review_post_bar(
        &self,
        detail: &Detail,
        run: &AutoReviewRun,
        is_posting: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected_inline = run
            .draft_comments
            .iter()
            .filter(|c| c.selected && !c.posted && c.commentable_line.is_some())
            .count();
        let selected_summary = run
            .draft_comments
            .iter()
            .filter(|c| c.selected && !c.posted && c.commentable_line.is_none())
            .count();
        let selected_total = selected_inline + selected_summary;

        let count_text = if selected_total == 0 {
            "No comments selected".to_owned()
        } else if selected_summary == 0 {
            format!(
                "{selected_inline} inline {} selected to post",
                if selected_inline == 1 { "comment" } else { "comments" }
            )
        } else if selected_inline == 0 {
            format!(
                "{selected_summary} summary {} selected to post",
                if selected_summary == 1 { "comment" } else { "comments" }
            )
        } else {
            format!(
                "{selected_total} comments selected ({selected_inline} inline, {selected_summary} in summary)"
            )
        };

        let has_summary = !self.auto_review.summary_input.read(cx).value().trim().is_empty();
        let make_post_btn = |id: &'static str,
                             label: &'static str,
                             event: ReviewEvent,
                             primary: bool,
                             danger: bool| {
            let (o, r, n, run_id) =
                (detail.owner.clone(), detail.repo.clone(), detail.number, run.id.clone());
            let mut btn = Button::new(id)
                .debug_selector(move || id.to_owned())
                .small()
                .label(label)
                .disabled(
                    is_posting
                        || (event != ReviewEvent::Approve && selected_total == 0 && !has_summary),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    let summary = this.auto_review.summary_input.read(cx).value().to_string();
                    cx.emit(PrReviewEvent::PostAutoReview {
                        owner: o.clone(),
                        repo: r.clone(),
                        number: n,
                        run_id: run_id.clone(),
                        event,
                        summary_body: summary,
                    });
                }));
            if primary {
                btn = btn.primary();
            } else if danger {
                btn = btn.danger();
            } else {
                btn = btn.outline();
            }
            btn
        };

        div()
            .mt_1()
            .p_3()
            .rounded_md()
            .bg(theme::surface0())
            .border_1()
            .border_color(theme::surface1())
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_size(px(12.))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(theme::text())
                    .child("Approve & Post Review to GitHub"),
            )
            .child(
                div()
                    .rounded_md()
                    .border_1()
                    .border_color(theme::surface1())
                    .bg(theme::base())
                    .child(Textarea::new(&self.auto_review.summary_input).appearance(false)),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(div().text_size(px(11.5)).text_color(theme::subtext()).child(
                        if is_posting {
                            "Posting review to GitHub…".to_owned()
                        } else {
                            count_text
                        },
                    ))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(make_post_btn(
                                "auto-review-post-comment",
                                "Post as Comment",
                                ReviewEvent::Comment,
                                true,
                                false,
                            ))
                            .child(make_post_btn(
                                "auto-review-post-request-changes",
                                "Request Changes",
                                ReviewEvent::RequestChanges,
                                false,
                                true,
                            ))
                            .child(make_post_btn(
                                "auto-review-post-approve",
                                "Approve",
                                ReviewEvent::Approve,
                                false,
                                false,
                            )),
                    ),
            )
            .into_any_element()
    }
}
