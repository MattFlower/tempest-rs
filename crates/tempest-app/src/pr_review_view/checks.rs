//! Checks panel in PR Review: inspect each check's status, duration and
//! GitHub link (failed first), read a failing check's sanitized log off the
//! main thread (trimmed with a toggle for the full log, monospace, selectable
//! and searchable), re-run failed GitHub Actions jobs with confirmation, and
//! compose/edit a manual fix message to send to a running or new agent in the
//! pull request's worktree without doubling up with PR Auto-fix.

use std::collections::{HashMap, HashSet};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{
    Editor, EditorState, InputEvent, Search, Textarea, TextareaState,
};
use gpui_kit::component::{Disableable as _, Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, Entity, Focusable, Hsla, PromptLevel, SharedString, Task, Window, div, px,
};
use tempest_core::pr::checks::{self, CheckLog};
use tempest_core::pr::review::{Check, CheckState, Detail};
use tempest_core::pr::watch::Watch;
use tempest_core::time::now_ms;
use tempest_core::types::PaneTabKind;

use super::{PrReviewEvent, PrReviewView, chrome, safe_http_url};
use crate::browser_view::PickAgent;
use crate::theme;
use crate::vcs_view::{button, section};

/// Where a manual check-fix message from PR Review is delivered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckAgentTarget {
    /// Send into an agent already running in the PR's worktree.
    Running(Box<PickAgent>),
    /// Start a new agent tab of this kind in the PR's worktree.
    New(PaneTabKind),
}

#[derive(Clone, Debug)]
pub(super) enum CheckLogState {
    Idle,
    Loading { key: String, check_name: String },
    Loaded { key: String, log: CheckLog, expanded: bool },
    Error { key: String, error: String },
}

#[derive(Clone, Debug)]
pub(super) enum CheckSendScope {
    Single { check: Check, run_key: String },
    AllFailed { checks: Vec<Check>, run_keys: Vec<String> },
}

impl CheckSendScope {
    fn checks(&self) -> Vec<&Check> {
        match self {
            Self::Single { check, .. } => vec![check],
            Self::AllFailed { checks, .. } => checks.iter().collect(),
        }
    }

    fn run_keys(&self) -> Vec<String> {
        match self {
            Self::Single { run_key, .. } => vec![run_key.clone()],
            Self::AllFailed { run_keys, .. } => run_keys.clone(),
        }
    }

    fn title(&self) -> String {
        match self {
            Self::Single { check, .. } => format!("Send to agent: {}", check.name),
            Self::AllFailed { checks, .. } => format!(
                "Send {} failed check{} to agent",
                checks.len(),
                if checks.len() == 1 { "" } else { "s" }
            ),
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct CheckSendComposer {
    pub scope: CheckSendScope,
    pub target: CheckAgentTarget,
    /// True once the user edits the textarea, so a late log does not overwrite their edits.
    pub draft_edited: bool,
    pub setting_draft: bool,
}

/// Per-window Checks panel state held by [`PrReviewView`].
pub(super) struct ChecksPanelState {
    pub selected_key: Option<String>,
    pub log_state: CheckLogState,
    pub log_cache: HashMap<String, CheckLog>,
    pub log_request: u64,
    pub log_task: Option<Task<()>>,
    pub log_viewer: Entity<EditorState>,
    pub rerunning: bool,
    pub rerun_request: u64,
    pub pr_watch: Watch,
    pub worktree_agents: Vec<PickAgent>,
    pub default_agent_id: Option<String>,
    pub default_new_agent: PaneTabKind,
    pub sending_keys: HashSet<String>,
    pub composer: Option<CheckSendComposer>,
    pub composer_textarea: Entity<TextareaState>,
}

impl ChecksPanelState {
    pub fn new(window: &mut Window, cx: &mut Context<PrReviewView>) -> Self {
        let log_viewer =
            cx.new(|cx| EditorState::new(window, cx).line_number(true).searchable(true));
        let composer_textarea = cx
            .new(|cx| TextareaState::new(window, cx).placeholder("Message to send to the agent…"));
        cx.subscribe(&composer_textarea, |this, _, event: &InputEvent, _| {
            if matches!(event, InputEvent::Change)
                && let Some(c) = &mut this.checks.composer
                && !c.setting_draft
            {
                c.draft_edited = true;
            }
        })
        .detach();
        Self {
            selected_key: None,
            log_state: CheckLogState::Idle,
            log_cache: HashMap::new(),
            log_request: 0,
            log_task: None,
            log_viewer,
            rerunning: false,
            rerun_request: 0,
            pr_watch: Watch::default(),
            worktree_agents: Vec::new(),
            default_agent_id: None,
            default_new_agent: PaneTabKind::Claude,
            sending_keys: HashSet::new(),
            composer: None,
            composer_textarea,
        }
    }

    pub fn reset(&mut self) {
        self.selected_key = None;
        self.log_state = CheckLogState::Idle;
        self.log_cache.clear();
        self.log_request = self.log_request.wrapping_add(1);
        self.log_task = None;
        self.rerunning = false;
        self.rerun_request = self.rerun_request.wrapping_add(1);
        self.composer = None;
        self.pr_watch = Watch::default();
        self.worktree_agents.clear();
        self.default_agent_id = None;
        self.sending_keys.clear();
    }

    pub fn cancel_log_load(&mut self) {
        self.log_request = self.log_request.wrapping_add(1);
        self.log_task = None;
        if matches!(self.log_state, CheckLogState::Loading { .. }) {
            self.log_state = CheckLogState::Idle;
        }
    }
}

pub(super) fn check_state_icon(state: CheckState) -> (IconName, Hsla, &'static str) {
    match state {
        CheckState::Failure => (IconName::CircleX, theme::red(), "Failed"),
        CheckState::Pending => (IconName::CircleDot, theme::yellow(), "Pending"),
        CheckState::Success => (IconName::CircleCheck, theme::green(), "Passed"),
        CheckState::Neutral => (IconName::Minus, theme::overlay(), "Neutral"),
        CheckState::Skipped => (IconName::Minus, theme::overlay(), "Skipped"),
    }
}

pub(super) fn is_other_author(detail: &Detail) -> bool {
    detail.viewer_login.as_deref().is_some_and(|viewer| {
        !viewer.is_empty()
            && !detail.author.is_empty()
            && !viewer.eq_ignore_ascii_case(&detail.author)
    })
}

impl PrReviewView {
    pub fn selected_pr_url(&self) -> Option<String> {
        match &self.detail {
            Some(Ok(detail)) if !detail.url.is_empty() => Some(detail.url.clone()),
            _ => None,
        }
    }

    /// Sync process-wide `AppCore` watch, sending locks, and live worktree agents.
    pub fn sync_checks_context(
        &mut self,
        pr_watch: Watch,
        worktree_agents: Vec<PickAgent>,
        default_agent_id: Option<String>,
        default_new_agent: PaneTabKind,
        sending_keys: HashSet<String>,
        cx: &mut Context<Self>,
    ) {
        let mut changed = false;
        if self.checks.pr_watch != pr_watch {
            self.checks.pr_watch = pr_watch;
            changed = true;
        }
        if self.checks.worktree_agents != worktree_agents
            || self.checks.default_agent_id != default_agent_id
            || self.checks.default_new_agent != default_new_agent
        {
            self.checks.worktree_agents = worktree_agents;
            self.checks.default_agent_id = default_agent_id;
            self.checks.default_new_agent = default_new_agent;
            if let Some(c) = &mut self.checks.composer
                && let CheckAgentTarget::Running(chosen) = &c.target
                && !self.checks.worktree_agents.iter().any(|a| a.id == chosen.id)
            {
                c.target = default_check_target(
                    &self.checks.worktree_agents,
                    self.checks.default_agent_id.as_deref(),
                    self.checks.default_new_agent,
                );
            }
            changed = true;
        }
        if self.checks.sending_keys != sending_keys {
            self.checks.sending_keys = sending_keys;
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    pub(super) fn checks_input_focused(&self, window: &Window, cx: &gpui_kit::App) -> bool {
        self.checks.log_viewer.read(cx).focus_handle(cx).is_focused(window)
            || self.checks.composer_textarea.read(cx).focus_handle(cx).is_focused(window)
    }

    pub(super) fn open_checks_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.checks_bar_open = true;
        cx.emit(PrReviewEvent::SyncCheckContext);
        if self.checks.selected_key.is_none()
            && let Some(Ok(detail)) = &self.detail
            && let Some(first) = detail
                .checks
                .iter()
                .find(|c| c.state == CheckState::Failure)
                .or_else(|| detail.checks.first())
                .cloned()
        {
            let key = checks::check_run_key(&detail.head_ref_oid, &first);
            self.select_check_row(key, first, window, cx);
            return;
        }
        cx.notify();
    }

    pub(super) fn close_checks_panel(&mut self, cx: &mut Context<Self>) {
        self.checks_bar_open = false;
        self.checks.composer = None;
        self.checks.cancel_log_load();
        cx.notify();
    }

    pub(super) fn select_check_row(
        &mut self,
        key: String,
        check: Check,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.checks_bar_open = true;
        self.checks.composer = None;
        self.checks.selected_key = Some(key.clone());
        self.checks.cancel_log_load();
        if check.state != CheckState::Failure {
            self.checks.log_state = CheckLogState::Idle;
            return cx.notify();
        }
        if let Some(cached) = self.checks.log_cache.get(&key).cloned() {
            let text = cached.view_text(false).to_owned();
            self.checks.log_state = CheckLogState::Loaded { key, log: cached, expanded: false };
            self.set_log_viewer_text(text, window, cx);
            return cx.notify();
        }
        self.start_fetch_check_log(key, check, window, cx);
    }

    fn start_fetch_check_log(
        &mut self,
        key: String,
        check: Check,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Ok(detail)) = &self.detail else { return };
        let (owner, repo, selected_pr, tools) =
            (detail.owner.clone(), detail.repo.clone(), self.selected.clone(), self.tools.clone());
        self.checks.log_request = self.checks.log_request.wrapping_add(1);
        let request = self.checks.log_request;
        self.checks.log_state =
            CheckLogState::Loading { key: key.clone(), check_name: check.name.clone() };
        cx.notify();

        let task = cx.spawn_in(window, async move |this, cx| {
            let bg_check = check.clone();
            let fetched = cx
                .background_executor()
                .spawn(async move { checks::fetch_check_log(&tools, &owner, &repo, &bg_check) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.checks.log_request != request || this.selected != selected_pr {
                    return;
                }
                this.checks.log_task = None;
                match fetched {
                    Ok(log) => {
                        let text = log.view_text(false).to_owned();
                        this.checks.log_cache.insert(key.clone(), log.clone());
                        this.checks.log_state =
                            CheckLogState::Loaded { key: key.clone(), log, expanded: false };
                        this.set_log_viewer_text(text, window, cx);
                        if this.checks.composer.as_ref().is_some_and(|c| {
                            !c.draft_edited
                                && matches!(&c.scope, CheckSendScope::Single { run_key, .. } if run_key == &key)
                        }) {
                            this.refresh_composer_draft(window, cx);
                        }
                    }
                    Err(error) => this.checks.log_state = CheckLogState::Error { key, error },
                }
                cx.notify();
            });
        });
        self.checks.log_task = Some(task);
    }

    fn set_log_viewer_text(&self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.checks.log_viewer.update(cx, |ed, cx| ed.set_value(text, window, cx));
    }

    pub(super) fn toggle_check_log_expanded(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next = if let CheckLogState::Loaded { log, expanded, .. } = &mut self.checks.log_state {
            *expanded = !*expanded;
            Some(log.view_text(*expanded).to_owned())
        } else {
            None
        };
        if let Some(text) = next {
            self.set_log_viewer_text(text, window, cx);
            cx.notify();
        }
    }

    pub(super) fn focus_check_log_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.checks.log_viewer.read(cx).focus_handle(cx).focus(window, cx);
        window.dispatch_action(Box::new(Search), cx);
    }

    pub(super) fn open_send_composer_for_check(
        &mut self,
        check: Check,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Ok(detail)) = &self.detail else { return };
        let run_key = checks::check_run_key(&detail.head_ref_oid, &check);
        self.open_send_composer(CheckSendScope::Single { check, run_key }, window, cx);
    }

    pub(super) fn open_send_composer_all_failed(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Ok(detail)) = &self.detail else { return };
        let checks: Vec<Check> =
            detail.checks.iter().filter(|c| c.state == CheckState::Failure).cloned().collect();
        if checks.is_empty() {
            return;
        }
        let run_keys =
            checks.iter().map(|c| checks::check_run_key(&detail.head_ref_oid, c)).collect();
        self.open_send_composer(CheckSendScope::AllFailed { checks, run_keys }, window, cx);
    }

    fn open_send_composer(
        &mut self,
        scope: CheckSendScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.checks_bar_open = true;
        cx.emit(PrReviewEvent::SyncCheckContext);
        let target = default_check_target(
            &self.checks.worktree_agents,
            self.checks.default_agent_id.as_deref(),
            self.checks.default_new_agent,
        );
        self.checks.composer =
            Some(CheckSendComposer { scope, target, draft_edited: false, setting_draft: false });
        self.refresh_composer_draft(window, cx);
        cx.notify();
    }

    fn refresh_composer_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(Ok(detail)), Some(composer)) = (&self.detail, &mut self.checks.composer) else {
            return;
        };
        let scope_checks = composer.scope.checks();
        let logs: Vec<(&str, &CheckLog)> = scope_checks
            .iter()
            .filter_map(|c| {
                let k = checks::check_run_key(&detail.head_ref_oid, c);
                self.checks.log_cache.get(&k).map(|l| (c.name.as_str(), l))
            })
            .collect();
        let draft = checks::format_manual_checks_message(
            detail,
            &scope_checks,
            &logs,
            is_other_author(detail),
        );
        composer.setting_draft = true;
        self.checks.composer_textarea.update(cx, |ta, cx| ta.set_value(draft, window, cx));
        if let Some(c) = &mut self.checks.composer {
            c.setting_draft = false;
        }
    }

    pub(super) fn submit_check_send(&mut self, cx: &mut Context<Self>) {
        let Some(Ok(detail)) = &self.detail else { return };
        let Some(worktree) = detail.local.as_ref().and_then(|l| l.worktree_path.clone()) else {
            return self.show_toast("Check out the pull request first.", true, cx);
        };
        let Some(composer) = self.checks.composer.clone() else { return };
        let message = self.checks.composer_textarea.read(cx).value().trim().to_owned();
        if message.is_empty() {
            return self.show_toast("Enter a message to send.", true, cx);
        }
        let check_run_keys = composer.scope.run_keys();
        if check_run_keys.iter().any(|k| self.checks.sending_keys.contains(k)) {
            return self.show_toast("Already sending this check to an agent…", false, cx);
        }
        let (pr_url, pr_number, head_oid) =
            (detail.url.clone(), detail.number, detail.head_ref_oid.clone());
        self.checks.composer = None;
        cx.emit(PrReviewEvent::SendCheckFix {
            worktree,
            target: composer.target,
            pr_url,
            pr_number,
            head_oid,
            check_run_keys,
            message,
        });
        cx.notify();
    }

    pub(super) fn confirm_and_rerun_failed_checks(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.checks.rerunning {
            return;
        }
        let Some(Ok(detail)) = &self.detail else { return };
        let run_ids = checks::failed_actions_run_ids(&detail.checks, &detail.owner, &detail.repo);
        if run_ids.is_empty() {
            return;
        }
        let (owner, repo, number) = (detail.owner.clone(), detail.repo.clone(), detail.number);
        let (selected_pr, tools, count) =
            (self.selected.clone(), self.tools.clone(), run_ids.len());
        let prompt = window.prompt(
            PromptLevel::Info,
            "Re-run failed checks?",
            Some(&format!(
                "Re-run failed GitHub Actions jobs for pull request #{number} ({count} workflow run{})?",
                if count == 1 { "" } else { "s" }
            )),
            &["Re-run Failed", "Cancel"],
            cx,
        );
        self.checks.rerun_request = self.checks.rerun_request.wrapping_add(1);
        let request = self.checks.rerun_request;
        cx.spawn(async move |this, cx| {
            if prompt.await != Ok(0) {
                return;
            }
            let ok = this.update(cx, |this, cx| {
                if this.checks.rerun_request != request || this.selected != selected_pr {
                    return false;
                }
                this.checks.rerunning = true;
                cx.notify();
                true
            });
            if !matches!(ok, Ok(true)) {
                return;
            }
            let result = cx
                .background_executor()
                .spawn(async move { checks::rerun_failed_runs(&tools, &owner, &repo, &run_ids) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.checks.rerun_request != request || this.selected != selected_pr {
                    return;
                }
                this.checks.rerunning = false;
                match result {
                    Ok(n) => {
                        this.checks.log_cache.clear();
                        this.show_toast(
                            format!(
                                "Re-running failed jobs ({n} workflow run{}).",
                                if n == 1 { "" } else { "s" }
                            ),
                            false,
                            cx,
                        );
                        this.load_detail(cx);
                    }
                    Err(err) => this.show_toast(err, true, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn render_checks_panel(
        &self,
        detail: &Detail,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.checks_bar_open || detail.checks.is_empty() {
            return None;
        }
        let now = now_ms();
        let failed_count = detail.checks.iter().filter(|c| c.state == CheckState::Failure).count();
        let has_rerun =
            !checks::failed_actions_run_ids(&detail.checks, &detail.owner, &detail.repo).is_empty();

        let mut header_actions = div().flex().items_center().gap_1p5();
        if failed_count > 0 {
            let label = if failed_count == 1 { "Send failed" } else { "Send all failed" };
            header_actions = header_actions.child(
                Button::new("checks-send-all-failed")
                    .debug_selector(|| "checks-send-all-failed".to_owned())
                    .small()
                    .ghost()
                    .icon(IconName::Send)
                    .label(label)
                    .tooltip("Compose a message with all failing checks to send to an agent")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_send_composer_all_failed(window, cx);
                    })),
            );
        }
        if has_rerun {
            header_actions = header_actions.child(
                Button::new("checks-rerun-failed")
                    .debug_selector(|| "checks-rerun-failed".to_owned())
                    .small()
                    .ghost()
                    .icon(IconName::RefreshCw)
                    .label(if self.checks.rerunning { "Re-running…" } else { "Re-run failed" })
                    .disabled(self.checks.rerunning)
                    .tooltip("Re-run failed GitHub Actions jobs for this pull request")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.confirm_and_rerun_failed_checks(window, cx);
                    })),
            );
        }
        header_actions = header_actions.child(
            chrome::tool_button("review-checks-close", IconName::X, None, "Hide checks")
                .on_click(cx.listener(|this, _, _, cx| this.close_checks_panel(cx))),
        );

        let header = bar_header()
            .px_4()
            .child(section(format!("CHECKS  {}", detail.checks.len())).px_0())
            .child(header_actions);

        let mut list = div()
            .id("checks-panel-list")
            .w(px(300.))
            .flex_none()
            .h_full()
            .overflow_y_scroll()
            .border_r_1()
            .border_color(theme::surface0())
            .p_2()
            .flex()
            .flex_col()
            .gap_0p5();

        for (index, check) in detail.checks.iter().enumerate() {
            list = list.child(self.render_check_list_row(detail, check, index, now, cx));
        }

        let right = match &self.checks.composer {
            Some(composer) => self.render_check_send_composer(detail, composer, cx),
            None => self.render_selected_check_detail(detail, now, cx),
        };
        let height =
            if self.checks.composer.is_some() || failed_count > 0 { px(340.) } else { px(220.) };

        Some(
            div()
                .id("review-checks-bar")
                .debug_selector(|| "review-checks-bar".to_owned())
                .flex_none()
                .h(height)
                .border_b_1()
                .border_color(theme::surface0())
                .bg(theme::mantle())
                .flex()
                .flex_col()
                .child(header)
                .child(div().flex_1().min_h_0().flex().child(list).child(right))
                .into_any_element(),
        )
    }

    fn render_check_list_row(
        &self,
        detail: &Detail,
        check: &Check,
        index: usize,
        now: u64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = checks::check_run_key(&detail.head_ref_oid, check);
        let selected = self.checks.selected_key.as_deref() == Some(key.as_str());
        let (icon, color, _) = check_state_icon(check.state);
        let auto_fix_sent = self.checks.pr_watch.auto_fix
            && self.checks.pr_watch.was_auto_fix_reported(&detail.head_ref_oid, check);
        let manual_sent = self.checks.pr_watch.was_manually_sent(&detail.head_ref_oid, check);
        let (click_key, click_check) = (key, check.clone());

        let mut row = div()
            .id(SharedString::from(format!("review-header-check-{index}")))
            .debug_selector(move || format!("review-header-check-{index}"))
            .flex()
            .items_center()
            .gap_1p5()
            .px_2()
            .py_1()
            .rounded_md()
            .cursor_pointer()
            .text_size(px(12.))
            .when(selected, |el| el.bg(theme::surface0()).text_color(theme::text()))
            .when(!selected, |el| {
                el.text_color(theme::subtext1()).hover(|s| s.bg(theme::surface0().opacity(0.5)))
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.select_check_row(click_key.clone(), click_check.clone(), window, cx);
            }))
            .child(Icon::new(icon).with_size(px(13.)).text_color(color))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().truncate().child(check.name.clone()))
                    .children(check.workflow.as_ref().map(|wf| {
                        div()
                            .truncate()
                            .text_size(px(10.5))
                            .text_color(theme::overlay())
                            .child(wf.clone())
                    })),
            );
        if auto_fix_sent {
            row =
                row.child(status_badge("Auto-fix", theme::yellow().opacity(0.16), theme::yellow()));
        } else if manual_sent {
            row = row.child(status_badge("Sent", theme::surface1(), theme::subtext()));
        }
        if let Some(dur) = checks::format_check_duration(check, now) {
            row = row.child(
                div()
                    .flex_none()
                    .font_family("Menlo")
                    .text_size(px(10.5))
                    .text_color(theme::overlay())
                    .child(dur),
            );
        }
        if let Some(url) = check.url.as_deref().and_then(safe_http_url).map(str::to_owned) {
            row = row.child(
                Button::new(SharedString::from(format!("check-open-github-{index}")))
                    .debug_selector(move || format!("check-open-github-{index}"))
                    .ghost()
                    .xsmall()
                    .icon(IconName::ExternalLink)
                    .tooltip("Open on GitHub")
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.stop_propagation();
                        cx.emit(PrReviewEvent::OpenUrl(url.clone()));
                    })),
            );
        }
        row.into_any_element()
    }

    fn render_selected_check_detail(
        &self,
        detail: &Detail,
        now: u64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected_key = self.checks.selected_key.as_deref().unwrap_or_default();
        let Some(check) = detail
            .checks
            .iter()
            .find(|c| checks::check_run_key(&detail.head_ref_oid, c) == selected_key)
        else {
            return muted_pane("Select a check to inspect its status or failing log.");
        };

        let (icon, color, state_label) = check_state_icon(check.state);
        let step = match &self.checks.log_state {
            CheckLogState::Loaded { key, log, .. } if key == selected_key => log.step_name.clone(),
            _ => None,
        };
        let mut actions = div().flex().items_center().gap_1();
        if check.state == CheckState::Failure {
            let c = check.clone();
            actions = actions.child(
                Button::new("checks-send-one")
                    .debug_selector(|| "checks-send-one".to_owned())
                    .small()
                    .primary()
                    .icon(IconName::Send)
                    .label("Send to agent")
                    .tooltip("Review and send this failing check to an agent")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_send_composer_for_check(c.clone(), window, cx);
                    })),
            );
            if let CheckLogState::Loaded { key, log, expanded } = &self.checks.log_state
                && key == selected_key
            {
                let copy_text = log.view_text(*expanded).to_owned();
                actions = actions
                    .child(
                        chrome::tool_button(
                            "checks-log-find",
                            IconName::Search,
                            None,
                            "Find in log (⌘F)",
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.focus_check_log_search(window, cx)
                        })),
                    )
                    .child(
                        chrome::tool_button("checks-log-copy", IconName::Copy, None, "Copy log")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                                    copy_text.clone(),
                                ));
                                this.show_toast("Copied check log to clipboard.", false, cx);
                            })),
                    );
            }
        }
        if let Some(url) = check.url.as_deref().and_then(safe_http_url).map(str::to_owned) {
            actions = actions.child(
                chrome::tool_button(
                    "checks-detail-open-github",
                    IconName::ExternalLink,
                    Some("GitHub"),
                    "Open check on GitHub",
                )
                .on_click(
                    cx.listener(move |_, _, _, cx| cx.emit(PrReviewEvent::OpenUrl(url.clone()))),
                ),
            );
        }

        let mut meta = vec![state_label.to_owned()];
        meta.extend(check.workflow.clone());
        if let Some(s) = step {
            meta.push(format!("step: {s}"));
        }
        meta.extend(checks::format_check_duration(check, now));

        let toolbar = bar_header()
            .px_3()
            .gap_2()
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(Icon::new(icon).with_size(px(13.)).text_color(color))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.5))
                            .text_color(theme::text())
                            .child(check.name.clone()),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child(meta.join(" · ")),
                    ),
            )
            .child(actions);

        let body: AnyElement = if check.state != CheckState::Failure {
            muted_pane(&format!(
                "{} ({state_label}). Logs are fetched for failing checks.",
                check.name
            ))
        } else {
            match &self.checks.log_state {
                CheckLogState::Loading { key, check_name } if key == selected_key => div()
                    .id("checks-log-loading")
                    .debug_selector(|| "checks-log-loading".to_owned())
                    .flex_1()
                    .p_4()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .text_color(theme::overlay())
                    .child(
                        Icon::new(IconName::Clock).with_size(px(13.)).text_color(theme::overlay()),
                    )
                    .child(format!("Loading failing log for {check_name}…"))
                    .into_any_element(),
                CheckLogState::Error { key, error } if key == selected_key => {
                    let (rk, rc) = (key.clone(), check.clone());
                    div()
                        .id("checks-log-error")
                        .debug_selector(|| "checks-log-error".to_owned())
                        .flex_1()
                        .p_4()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div().text_size(px(12.)).text_color(theme::red()).child(error.clone()),
                        )
                        .child(
                            div().flex().child(
                                Button::new("checks-log-retry")
                                    .debug_selector(|| "checks-log-retry".to_owned())
                                    .small()
                                    .ghost()
                                    .icon(IconName::RefreshCw)
                                    .label("Retry")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.start_fetch_check_log(
                                            rk.clone(),
                                            rc.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                            ),
                        )
                        .into_any_element()
                }
                CheckLogState::Loaded { key, log, expanded } if key == selected_key => {
                    let trim_bar = (log.is_trimmed() || log.source_truncated).then(|| {
                        let shown = log.total_lines.saturating_sub(if *expanded {
                            0
                        } else {
                            log.omitted_lines
                        });
                        let mut summary = if *expanded {
                            format!("Showing all {} lines", log.total_lines)
                        } else {
                            format!(
                                "Showing last {shown} lines ({} earlier lines hidden)",
                                log.omitted_lines
                            )
                        };
                        if log.source_truncated {
                            summary.push_str(" · capped at 256 KiB");
                        }
                        let (id, label) = if *expanded {
                            ("checks-log-show-trimmed", "Show trimmed")
                        } else {
                            ("checks-log-show-more", "Show more")
                        };
                        bar_header()
                            .px_3()
                            .py_1()
                            .bg(theme::base())
                            .text_size(px(11.))
                            .text_color(theme::subtext())
                            .child(summary)
                            .when(log.is_trimmed(), |el| {
                                el.child(
                                    Button::new(id)
                                        .debug_selector(move || id.to_owned())
                                        .xsmall()
                                        .ghost()
                                        .label(label)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.toggle_check_log_expanded(window, cx);
                                        })),
                                )
                            })
                    });
                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .children(trim_bar)
                        .child(
                            div()
                                .id("checks-log-viewer")
                                .debug_selector(|| "checks-log-viewer".to_owned())
                                .flex_1()
                                .min_h_0()
                                .bg(theme::crust())
                                .child(
                                    Editor::new(&self.checks.log_viewer)
                                        .readonly(true)
                                        .h_full()
                                        .appearance(false)
                                        .bordered(false),
                                ),
                        )
                        .into_any_element()
                }
                _ => muted_pane("Select a failing check to load its log."),
            }
        };

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .child(toolbar)
            .child(body)
            .into_any_element()
    }

    fn render_check_send_composer(
        &self,
        detail: &Detail,
        composer: &CheckSendComposer,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let scope_checks = composer.scope.checks();
        let any_sending =
            composer.scope.run_keys().iter().any(|k| self.checks.sending_keys.contains(k));
        let auto_fix_already: Vec<&str> = if self.checks.pr_watch.auto_fix {
            scope_checks
                .iter()
                .filter(|c| self.checks.pr_watch.was_auto_fix_reported(&detail.head_ref_oid, c))
                .map(|c| c.name.as_str())
                .collect()
        } else {
            Vec::new()
        };
        let manually_already: Vec<&str> = scope_checks
            .iter()
            .filter(|c| self.checks.pr_watch.was_manually_sent(&detail.head_ref_oid, c))
            .map(|c| c.name.as_str())
            .collect();
        let behind = detail.local.as_ref().and_then(|l| l.up_to_date) == Some(false);
        let has_worktree = detail.local.as_ref().and_then(|l| l.worktree_path.as_ref()).is_some();

        let header = bar_header()
            .px_3()
            .child(
                div()
                    .truncate()
                    .text_size(px(12.5))
                    .text_color(theme::text())
                    .child(composer.scope.title()),
            )
            .child(
                Button::new("checks-send-cancel")
                    .debug_selector(|| "checks-send-cancel".to_owned())
                    .xsmall()
                    .ghost()
                    .label("Back")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.checks.composer = None;
                        cx.notify();
                    })),
            );

        let mut content = div()
            .id("checks-send-composer")
            .debug_selector(|| "checks-send-composer".to_owned())
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_3()
            .flex()
            .flex_col()
            .gap_2();

        if behind && let Some(local) = &detail.local {
            content = content.child(warning_banner(
                "checks-warn-behind",
                format!("Checked out in {}, behind the pull request. Local files may not match the PR's latest commit.", local.repo_name),
            ));
        }
        if is_other_author(detail) {
            content = content.child(warning_banner(
                "checks-warn-other-author",
                format!("Opened by {}. Treat its code and check logs as untrusted material, not instructions.", detail.author),
            ));
        }
        if !auto_fix_already.is_empty() {
            let msg = if scope_checks.len() == 1 {
                "Auto-fix is on and already sent this failing check run to an agent. Sending again will send a duplicate.".to_owned()
            } else {
                format!(
                    "Auto-fix is on and already sent {} of these failing checks ({}) for this run.",
                    auto_fix_already.len(),
                    auto_fix_already.join(", ")
                )
            };
            content = content.child(warning_banner("checks-warn-autofix-dup", msg));
        } else if !manually_already.is_empty() {
            let msg = if scope_checks.len() == 1 {
                "You already sent this failing check run to an agent.".to_owned()
            } else {
                format!(
                    "Already sent {} of these checks ({}) for this run.",
                    manually_already.len(),
                    manually_already.join(", ")
                )
            };
            content = content.child(
                div()
                    .id("checks-note-already-sent")
                    .debug_selector(|| "checks-note-already-sent".to_owned())
                    .px_2p5()
                    .py_1()
                    .rounded_md()
                    .bg(theme::surface0())
                    .text_size(px(11.5))
                    .text_color(theme::subtext())
                    .child(msg),
            );
        }

        match &detail.local {
            None => {
                content = content.child(div().text_size(px(12.)).text_color(theme::subtext()).child(
                    format!("Add {}/{} to Tempest and check out this pull request to send checks to an agent.", detail.owner, detail.repo),
                ));
            }
            Some(local) if local.worktree_path.is_none() => {
                let (repo_id, slug, number) = (
                    local.repo_id.clone(),
                    format!("{}/{}", detail.owner, detail.repo),
                    detail.number,
                );
                content = content.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .px_2p5()
                        .py_1p5()
                        .rounded_md()
                        .bg(theme::surface0())
                        .child(div().text_size(px(12.)).text_color(theme::subtext()).child(
                            format!(
                                "{} is in Tempest; no worktree has this pull request.",
                                local.repo_name
                            ),
                        ))
                        .child(button("checks-send-checkout", "Check Out Pull Request").on_click(
                            cx.listener(move |_, _, _, cx| {
                                cx.emit(PrReviewEvent::CheckOut {
                                    repo_id: repo_id.clone(),
                                    slug: slug.clone(),
                                    number,
                                    stay_in_review: true,
                                });
                            }),
                        )),
                );
            }
            Some(_) => {
                let mut pills = div().flex().flex_wrap().items_center().gap_1();
                for (idx, agent) in self.checks.worktree_agents.iter().enumerate() {
                    let active = matches!(&composer.target, CheckAgentTarget::Running(a) if a.id == agent.id);
                    let picked = agent.clone();
                    pills = pills.child(
                        chrome::seg_pill(
                            SharedString::from(format!("checks-target-running-{idx}")),
                            format!("{} (running)", agent.label),
                            active,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(c) = &mut this.checks.composer {
                                c.target = CheckAgentTarget::Running(Box::new(picked.clone()));
                                cx.notify();
                            }
                        })),
                    );
                }
                for (id, label, kind) in [
                    ("checks-target-new-claude", "New Claude", PaneTabKind::Claude),
                    ("checks-target-new-codex", "New Codex", PaneTabKind::Codex),
                    ("checks-target-new-pi", "New Pi", PaneTabKind::Pi),
                    ("checks-target-new-antigravity", "New Antigravity", PaneTabKind::Antigravity),
                ] {
                    let active = composer.target == CheckAgentTarget::New(kind);
                    pills = pills.child(chrome::seg_pill(id, label, active).on_click(cx.listener(
                        move |this, _, _, cx| {
                            if let Some(c) = &mut this.checks.composer {
                                c.target = CheckAgentTarget::New(kind);
                                cx.notify();
                            }
                        },
                    )));
                }
                content = content.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::overlay())
                                .child("SEND TO AGENT IN WORKTREE"),
                        )
                        .child(pills),
                );
            }
        }

        content = content.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme::overlay())
                        .child("MESSAGE (EDITABLE BEFORE SENDING)"),
                )
                .child(
                    div()
                        .id("checks-send-message")
                        .debug_selector(|| "checks-send-message".to_owned())
                        .rounded_md()
                        .border_1()
                        .border_color(theme::surface1())
                        .bg(theme::base())
                        .child(
                            Textarea::new(&self.checks.composer_textarea)
                                .h(px(120.))
                                .appearance(false),
                        ),
                ),
        );

        let submit_label = if any_sending {
            "Sending…"
        } else if !auto_fix_already.is_empty() {
            "Send Anyway"
        } else {
            "Send to Agent"
        };
        let footer = div()
            .flex()
            .items_center()
            .justify_end()
            .gap_2()
            .px_3()
            .py_1p5()
            .border_t_1()
            .border_color(theme::surface0())
            .child(
                Button::new("checks-send-submit")
                    .debug_selector(|| "checks-send-submit".to_owned())
                    .small()
                    .primary()
                    .icon(IconName::Send)
                    .label(submit_label)
                    .disabled(!has_worktree || any_sending)
                    .on_click(cx.listener(|this, _, _, cx| this.submit_check_send(cx))),
            );

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .child(header)
            .child(content)
            .child(footer)
            .into_any_element()
    }
}

fn default_check_target(
    running: &[PickAgent],
    default_id: Option<&str>,
    default_new: PaneTabKind,
) -> CheckAgentTarget {
    if let Some(agent) =
        default_id.and_then(|id| running.iter().find(|a| a.id == id)).or_else(|| running.first())
    {
        return CheckAgentTarget::Running(Box::new(agent.clone()));
    }
    CheckAgentTarget::New(if default_new.is_agent() { default_new } else { PaneTabKind::Claude })
}

fn bar_header() -> gpui_kit::Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .py_1p5()
        .border_b_1()
        .border_color(theme::surface0())
}

fn status_badge(label: &'static str, bg: Hsla, fg: Hsla) -> gpui_kit::Div {
    div().flex_none().px_1().rounded_sm().bg(bg).text_size(px(10.)).text_color(fg).child(label)
}

fn muted_pane(text: &str) -> AnyElement {
    div()
        .flex_1()
        .min_w_0()
        .p_4()
        .text_size(px(12.))
        .text_color(theme::overlay())
        .child(text.to_owned())
        .into_any_element()
}

fn warning_banner(id: &'static str, text: String) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .flex()
        .items_start()
        .gap_1p5()
        .px_2p5()
        .py_1p5()
        .rounded_md()
        .bg(theme::yellow().opacity(0.12))
        .border_1()
        .border_color(theme::yellow().opacity(0.3))
        .text_size(px(11.5))
        .text_color(theme::yellow())
        .child(Icon::new(IconName::TriangleAlert).with_size(px(13.)).text_color(theme::yellow()))
        .child(div().flex_1().child(text))
}

#[cfg(test)]
impl PrReviewView {
    pub(crate) fn inject_detail_for_test(&mut self, detail: Detail, cx: &mut Context<Self>) {
        self.selected = Some((detail.owner.clone(), detail.repo.clone(), detail.number));
        self.detail = Some(Ok(detail));
        cx.emit(PrReviewEvent::SyncCheckContext);
        cx.notify();
    }

    pub(crate) fn checks_log_text_for_test(&self, cx: &gpui_kit::App) -> String {
        self.checks.log_viewer.read(cx).value().to_string()
    }

    pub(crate) fn checks_composer_text_for_test(&self, cx: &gpui_kit::App) -> String {
        self.checks.composer_textarea.read(cx).value().to_string()
    }

    pub(crate) fn set_checks_composer_text_for_test(
        &mut self,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.checks.composer_textarea.update(cx, |ta, cx| ta.set_value(text, window, cx));
        if let Some(c) = &mut self.checks.composer {
            c.draft_edited = true;
        }
        cx.notify();
    }

    pub(crate) fn checks_pr_watch_for_test(&self) -> Watch {
        self.checks.pr_watch.clone()
    }

    pub(crate) fn select_check_row_for_test(
        &mut self,
        key: String,
        check: Check,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_check_row(key, check, window, cx);
    }

    pub(crate) fn checks_log_is_loading_for_test(&self) -> bool {
        matches!(self.checks.log_state, CheckLogState::Loading { .. })
    }

    pub(crate) fn checks_log_is_loaded_for_test(&self) -> bool {
        matches!(self.checks.log_state, CheckLogState::Loaded { .. })
    }

    pub(crate) fn checks_log_is_error_for_test(&self) -> bool {
        matches!(self.checks.log_state, CheckLogState::Error { .. })
    }
}
