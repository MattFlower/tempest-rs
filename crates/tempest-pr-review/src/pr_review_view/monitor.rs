//! PR Review Summary UI for the review-reply monitor and draft reply cards.
//!
//! Ported from tempest2's `PRSummary.tsx` (`ReplyMonitorToggle`, `ReplyDrafts`)
//! and `components/pr/DraftCard.tsx`.

use std::collections::HashSet;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::component::{Disableable as _, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, Entity, Hsla, SharedString, Window, div, px};
use tempest_core::pr::monitor::{DraftStatus, PrDraft};
use tempest_core::pr::review::Detail;
use tempest_core::time::{now_ms, parse_iso8601};
use tempest_ui::theme;
use tempest_ui::widgets::section;

use super::{PrReviewEvent, PrReviewView};

/// Live PR monitor state pushed into [`PrReviewView`] from `AppCore`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrMonitorContext {
    pub worktree_path: String,
    pub monitoring: bool,
    pub last_poll: Option<String>,
    pub drafts: Vec<PrDraft>,
    pub busy: bool,
    pub error: Option<String>,
    pub approving_draft_ids: HashSet<String>,
}

/// View-local UI state for editing/dismissing draft replies inside PR Review.
pub(super) struct MonitorPanelState {
    pub(super) context: Option<PrMonitorContext>,
    pub(super) editing_draft_id: Option<String>,
    pub(super) editing_input: Entity<TextareaState>,
    pub(super) dismiss_confirm_id: Option<String>,
}

impl MonitorPanelState {
    pub(super) fn new(window: &mut Window, cx: &mut Context<PrReviewView>) -> Self {
        let editing_input =
            cx.new(|cx| TextareaState::new(window, cx).placeholder("Edit draft reply…"));
        Self { context: None, editing_draft_id: None, editing_input, dismiss_confirm_id: None }
    }
}

impl PrReviewView {
    /// Selected pull request number, if its detail has loaded.
    pub fn selected_pr_number(&self) -> Option<u64> {
        let Some(Ok(detail)) = &self.detail else {
            return None;
        };
        Some(detail.number)
    }

    /// Receive the latest process-wide PR monitor state for the selected PR.
    pub fn sync_monitor_context(
        &mut self,
        context: Option<PrMonitorContext>,
        cx: &mut Context<Self>,
    ) {
        if self.monitor.context == context {
            return;
        }
        // Clear inline edit/dismiss state if the draft disappeared.
        if let Some(id) = &self.monitor.editing_draft_id
            && !context.as_ref().is_some_and(|c| c.drafts.iter().any(|d| &d.id == id))
        {
            self.monitor.editing_draft_id = None;
        }
        if let Some(id) = &self.monitor.dismiss_confirm_id
            && !context.as_ref().is_some_and(|c| c.drafts.iter().any(|d| &d.id == id))
        {
            self.monitor.dismiss_confirm_id = None;
        }
        self.monitor.context = context;
        cx.notify();
    }

    /// Render the "Draft replies to reviews" toggle and draft reply cards for
    /// the user's own checked-out pull request.
    pub(super) fn render_summary_monitor(
        &self,
        detail: &Detail,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let mine = detail.viewer_login.as_deref() == Some(detail.author.as_str());
        if !mine {
            return None;
        }
        let worktree = detail.local.as_ref()?.worktree_path.clone()?;
        let ctx = self.monitor.context.as_ref().filter(|c| c.worktree_path == worktree);
        let monitoring = ctx.is_some_and(|c| c.monitoring);
        let busy = ctx.is_some_and(|c| c.busy);
        let last_poll = ctx.and_then(|c| c.last_poll.as_deref());
        let error = ctx.and_then(|c| c.error.as_deref());
        let drafts: &[PrDraft] = ctx.map(|c| c.drafts.as_slice()).unwrap_or(&[]);
        let approving = ctx.map(|c| &c.approving_draft_ids);

        let mut container = div().flex().flex_col().gap_3();

        // --- Reply monitor toggle ---
        let (owner, repo, number, url) =
            (detail.owner.clone(), detail.repo.clone(), detail.number, detail.url.clone());
        let wt_toggle = worktree.clone();
        let toggle = Checkbox::new("pr-monitor-toggle")
            .small()
            .checked(monitoring)
            .disabled(busy)
            .label("Draft replies to reviews")
            .on_click(cx.listener(move |_, checked: &bool, _, cx| {
                cx.emit(PrReviewEvent::TogglePrMonitor {
                    worktree: wt_toggle.clone(),
                    owner: owner.clone(),
                    repo: repo.clone(),
                    number,
                    url: url.clone(),
                    enable: *checked,
                });
            }));

        let status_line = if monitoring {
            match last_poll.and_then(format_short_age) {
                Some(age) => format!("Watching for new review comments · checked {age}."),
                None => "Watching for new review comments.".to_owned(),
            }
        } else {
            "An agent drafts a reply to each new review comment for you to approve.".to_owned()
        };

        let mut header_row = div().flex().items_center().justify_between().gap_2().child(toggle);
        if monitoring {
            let wt_poll = worktree.clone();
            header_row = header_row.child(
                Button::new("pr-monitor-check-now").xsmall().ghost().label("Check now").on_click(
                    cx.listener(move |_, _, _, cx| {
                        cx.emit(PrReviewEvent::PollPrMonitorNow { worktree: wt_poll.clone() });
                    }),
                ),
            );
        }

        let mut toggle_card = div()
            .id("pr-monitor-section")
            .debug_selector(|| "pr-monitor-section".to_owned())
            .flex()
            .flex_col()
            .gap_1()
            .p_3()
            .rounded_md()
            .bg(theme::mantle())
            .border_1()
            .border_color(theme::surface1())
            .child(header_row)
            .child(div().text_size(px(12.)).text_color(theme::overlay()).child(status_line));

        if let Some(err) = error {
            toggle_card = toggle_card
                .child(div().text_size(px(12.)).text_color(theme::red()).child(err.to_owned()));
        }
        container = container.child(toggle_card);

        // --- Draft replies list (only shown when monitoring & non-empty) ---
        if monitoring && !drafts.is_empty() {
            let pending: Vec<&PrDraft> = drafts
                .iter()
                .filter(|d| matches!(d.status, DraftStatus::Pending | DraftStatus::Failed))
                .collect();
            let done: Vec<&PrDraft> = drafts
                .iter()
                .filter(|d| !matches!(d.status, DraftStatus::Pending | DraftStatus::Failed))
                .collect();

            let heading = if pending.is_empty() {
                "DRAFT REPLIES".to_owned()
            } else {
                format!("DRAFT REPLIES  ({})", pending.len())
            };
            let mut list = div().flex().flex_col().gap_2().child(section(heading).px_0());
            for (idx, draft) in pending.iter().chain(done.iter()).enumerate() {
                let dimmed = !matches!(draft.status, DraftStatus::Pending | DraftStatus::Failed);
                let is_approving = approving.is_some_and(|set| set.contains(&draft.id));
                list = list.child(self.render_draft_card(draft, idx, dimmed, is_approving, cx));
            }
            container = container.child(list);
        }

        Some(container.into_any_element())
    }

    fn render_draft_card(
        &self,
        draft: &PrDraft,
        index: usize,
        dimmed: bool,
        is_approving: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_actionable = matches!(draft.status, DraftStatus::Pending | DraftStatus::Failed);
        let is_editing = self.monitor.editing_draft_id.as_deref() == Some(draft.id.as_str());
        let is_confirming_dismiss =
            self.monitor.dismiss_confirm_id.as_deref() == Some(draft.id.as_str());

        let (badge_label, badge_color, border) = draft_status_style(draft.status);
        let mut header = div().flex().items_center().gap_2().px_3().py_2().child(
            div()
                .text_size(px(10.))
                .font_weight(gpui_kit::FontWeight::BOLD)
                .text_color(badge_color)
                .child(format!("● {badge_label}")),
        );
        if let Some(author) = &draft.original_author {
            header = header.child(
                div().text_size(px(12.)).text_color(theme::subtext()).child(format!("@{author}")),
            );
        }
        if let Some(path) = &draft.original_path {
            let loc = match draft.original_line {
                Some(line) => format!("{path}:{line}"),
                None => path.clone(),
            };
            header = header
                .child(div().text_size(px(12.)).text_color(theme::overlay()).child("on"))
                .child(
                    div()
                        .font_family("Menlo")
                        .text_size(px(11.))
                        .text_color(theme::subtext())
                        .child(loc),
                );
        }
        header = header.child(div().flex_1());
        if let Some(age) = format_short_age(&draft.created_at) {
            header = header.child(div().text_size(px(11.)).text_color(theme::overlay()).child(age));
        }

        // Original review comment.
        let orig_body =
            draft.original_body.as_deref().filter(|s| !s.is_empty()).unwrap_or("(no comment body)");
        let comment_section = div()
            .flex()
            .flex_col()
            .gap_1()
            .px_3()
            .py_2()
            .bg(theme::mantle())
            .child(
                div()
                    .text_size(px(10.))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(theme::overlay())
                    .child("REVIEW COMMENT"),
            )
            .child(div().text_size(px(12.)).text_color(theme::text()).child(orig_body.to_owned()));

        // Draft reply (or inline editor).
        let mut reply_section = div().flex().flex_col().gap_1().px_3().py_2().child(
            div()
                .text_size(px(10.))
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(theme::overlay())
                .child("DRAFT REPLY"),
        );
        if is_editing {
            let save_id = draft.id.clone();
            reply_section = reply_section
                .child(
                    div()
                        .h(px(80.))
                        .rounded_sm()
                        .border_1()
                        .border_color(theme::surface1())
                        .bg(theme::mantle())
                        .overflow_hidden()
                        .child(
                            Textarea::new(&self.monitor.editing_input).appearance(false).h(px(80.)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .mt_1()
                        .child(
                            Button::new(SharedString::from(format!("draft-save-{index}")))
                                .xsmall()
                                .primary()
                                .label("Save")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let text =
                                        this.monitor.editing_input.read(cx).value().to_string();
                                    this.monitor.editing_draft_id = None;
                                    cx.emit(PrReviewEvent::UpdatePrDraftText {
                                        draft_id: save_id.clone(),
                                        text,
                                    });
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("draft-cancel-edit-{index}")))
                                .xsmall()
                                .outline()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.monitor.editing_draft_id = None;
                                    cx.notify();
                                })),
                        ),
                );
        } else {
            reply_section = reply_section.child(
                div()
                    .px_2()
                    .py_1p5()
                    .rounded_sm()
                    .bg(theme::mantle())
                    .text_size(px(12.))
                    .text_color(theme::text())
                    .child(draft.reply_text.clone()),
            );
        }

        // Code change indicator.
        let code_row = if draft.has_code_change {
            let mut row = div()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_1p5()
                .bg(theme::green().opacity(0.06))
                .child(div().text_size(px(11.)).text_color(theme::green()).child("◆ Code change:"))
                .child(
                    div()
                        .flex_1()
                        .text_size(px(12.))
                        .text_color(theme::subtext())
                        .child(draft.commit_description.clone().unwrap_or_default()),
                );
            if let Some(commit_ref) = &draft.commit_ref {
                row = row.child(
                    div()
                        .font_family("Menlo")
                        .text_size(px(11.))
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .bg(theme::surface1())
                        .text_color(theme::text())
                        .child(commit_ref.clone()),
                );
            }
            row
        } else {
            div().px_3().py_1p5().child(
                div()
                    .text_size(px(12.))
                    .text_color(theme::subtext())
                    .child("Reply only — no code change"),
            )
        };

        let divider = || div().h(px(1.)).w_full().bg(theme::surface1());

        let mut card = div()
            .id(SharedString::from(format!("pr-draft-card-{index}")))
            .debug_selector(move || format!("pr-draft-card-{index}"))
            .flex()
            .flex_col()
            .rounded_md()
            .bg(theme::surface0())
            .border_1()
            .border_color(border)
            .overflow_hidden()
            .child(header)
            .child(divider())
            .child(comment_section)
            .child(divider())
            .child(reply_section)
            .child(divider())
            .child(code_row);

        if is_actionable {
            let mut actions = div().flex().items_center().gap_2().px_3().py_2();
            if !is_confirming_dismiss {
                let approve_id = draft.id.clone();
                let approve_label = if is_approving {
                    "Posting…"
                } else if draft.status == DraftStatus::Failed {
                    "Retry"
                } else {
                    "Approve"
                };
                let edit_id = draft.id.clone();
                let edit_initial = draft.reply_text.clone();
                let dismiss_id = draft.id.clone();
                actions = actions
                    .child(
                        Button::new(SharedString::from(format!("draft-approve-{index}")))
                            .xsmall()
                            .success()
                            .disabled(is_approving)
                            .label(approve_label)
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(PrReviewEvent::ApprovePrDraft {
                                    draft_id: approve_id.clone(),
                                });
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("draft-edit-{index}")))
                            .xsmall()
                            .outline()
                            .label("Edit Reply")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.monitor.editing_draft_id = Some(edit_id.clone());
                                this.monitor.editing_input.update(cx, |input, cx| {
                                    input.set_value(&edit_initial, window, cx);
                                });
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("draft-dismiss-{index}")))
                            .xsmall()
                            .outline()
                            .label("Dismiss")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.monitor.dismiss_confirm_id = Some(dismiss_id.clone());
                                cx.notify();
                            })),
                    );
            } else {
                let id_abandon = draft.id.clone();
                let id_keep = draft.id.clone();
                actions = actions
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::subtext())
                            .child("Abandon code changes too?"),
                    )
                    .child(
                        Button::new(SharedString::from(format!("draft-dismiss-abandon-{index}")))
                            .xsmall()
                            .danger()
                            .label("Dismiss & Abandon")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.monitor.dismiss_confirm_id = None;
                                cx.emit(PrReviewEvent::DismissPrDraft {
                                    draft_id: id_abandon.clone(),
                                    abandon: true,
                                });
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("draft-dismiss-keep-{index}")))
                            .xsmall()
                            .outline()
                            .label("Dismiss & Keep")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.monitor.dismiss_confirm_id = None;
                                cx.emit(PrReviewEvent::DismissPrDraft {
                                    draft_id: id_keep.clone(),
                                    abandon: false,
                                });
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("draft-dismiss-cancel-{index}")))
                            .xsmall()
                            .ghost()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.monitor.dismiss_confirm_id = None;
                                cx.notify();
                            })),
                    );
            }
            card = card.child(divider()).child(actions);
        }

        if draft.status == DraftStatus::Sent {
            card = card.child(divider()).child(div().px_3().py_2().child(
                div().text_size(px(12.)).text_color(theme::green()).child("Reply posted to GitHub"),
            ));
        } else if draft.status == DraftStatus::Failed {
            let msg = draft.failure_message.as_deref().unwrap_or("Failed to post reply");
            card = card.child(divider()).child(
                div().px_3().py_2().bg(theme::red().opacity(0.06)).child(
                    div()
                        .font_family("Menlo")
                        .text_size(px(11.))
                        .text_color(theme::red())
                        .child(msg.to_owned()),
                ),
            );
        }

        if dimmed { card.opacity(0.6).into_any_element() } else { card.into_any_element() }
    }
}

fn draft_status_style(status: DraftStatus) -> (&'static str, Hsla, Hsla) {
    match status {
        DraftStatus::Pending => ("PENDING", theme::yellow(), theme::yellow().opacity(0.35)),
        DraftStatus::Approved => ("APPROVED", theme::blue(), theme::blue().opacity(0.35)),
        DraftStatus::Sent => ("SENT", theme::green(), theme::green().opacity(0.35)),
        DraftStatus::Failed => ("FAILED", theme::red(), theme::red().opacity(0.35)),
        DraftStatus::Dismissed => ("DISMISSED", theme::overlay(), theme::surface1()),
    }
}

fn format_short_age(iso: &str) -> Option<String> {
    let then = parse_iso8601(iso)?;
    if then < 0 {
        return None;
    }
    let diff_secs = now_ms().saturating_sub(then as u64) / 1000;
    if diff_secs < 60 {
        Some("just now".to_owned())
    } else if diff_secs < 3600 {
        Some(format!("{}m ago", diff_secs / 60))
    } else if diff_secs < 86_400 {
        Some(format!("{}h ago", diff_secs / 3600))
    } else {
        Some(format!("{}d ago", diff_secs / 86_400))
    }
}
