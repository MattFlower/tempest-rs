//! Checks panel in PR Review: inspect each check's status, duration and
//! GitHub link (failed first), read a failing check's sanitized log off the
//! main thread (trimmed with a toggle for the full log, monospace, selectable
//! and searchable), re-run failed GitHub Actions jobs with confirmation, and
//! compose/edit a manual fix message to send to a running or new agent in the
//! pull request's worktree without doubling up with PR Auto-fix.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{
    Editor, EditorState, InputEvent, Search, Textarea, TextareaState,
};
use gpui_kit::component::{Disableable as _, Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, ClickEvent, Context, Entity, Focusable, Hsla, PromptLevel, SharedString, Task,
    Window, div, px,
};
use tempest_core::pr::checks::{self, CheckLog, safe_http_url};
use tempest_core::pr::review::{self, Check, CheckState, Detail};
use tempest_core::pr::review_state::ReviewTelemetryEvent;
use tempest_core::pr::watch::Watch;
use tempest_core::time::now_ms;
use tempest_core::types::PaneTabKind;

use super::{PrReviewEvent, PrReviewView, chrome};
use tempest_ui::theme;
use tempest_ui::widgets::{PickAgent, button, section};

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

/// An unconfirmed new-agent launch for a manual check-fix send on this PR,
/// surfaced so hookless or local PTY launches can be explicitly confirmed or
/// dismissed/retried without heuristic timers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnconfirmedCheckLaunch {
    pub terminal_id: String,
    pub label: String,
}

#[derive(Clone, Debug)]
pub(super) struct CheckSendComposer {
    pub scope: CheckSendScope,
    /// PR head commit snapshotted when the composer was opened or refreshed.
    pub head_oid: String,
    /// Destination worktree snapshotted when composing.
    pub worktree_path: Option<String>,
    /// Worktree behind/up-to-date status snapshotted when composing.
    pub up_to_date: Option<bool>,
    /// Confirmed PR ownership snapshotted when composing (controls push wording).
    pub confirmed_own_pr: bool,
    pub target: CheckAgentTarget,
    /// Set when the selected running agent exits or is replaced by a new
    /// incarnation so we require explicit re-selection.
    pub target_exited: bool,
    /// Set when the PR head, targeted checks, or instruction-relevant context
    /// changed underneath an open composer; preserves the user's edited draft.
    pub stale_reason: Option<String>,
    /// Whether the current scope can be unambiguously rebound to the latest
    /// detail (false when no failures remain or a single check vanished/became
    /// ambiguous).
    pub can_rebind_scope: bool,
    pub submission_id: u64,
    pub draft_rev: u64,
    pub submitting: bool,
    pub draft_edited: bool,
    pub setting_draft: bool,
}

/// Per-window Checks panel state held by [`PrReviewView`].
pub(super) struct ChecksPanelState {
    pub selected_key: Option<String>,
    pub log_state: CheckLogState,
    pub log_cache: HashMap<String, CheckLog>,
    pub log_request: u64,
    pub log_cancel: Option<Arc<AtomicBool>>,
    pub log_task: Option<Task<()>>,
    pub log_viewer: Entity<EditorState>,
    pub pr_watch: Watch,
    pub worktree_agents: Vec<PickAgent>,
    pub default_agent_id: Option<String>,
    pub default_new_agent: PaneTabKind,
    pub sending_keys: HashSet<String>,
    /// Workflow run IDs currently being re-run across any window (from `AppCore`).
    pub rerunning_runs: HashSet<u64>,
    /// Started new-agent check-fix launches for this PR awaiting confirmation.
    pub unconfirmed_launches: Vec<UnconfirmedCheckLaunch>,
    pub next_submission_id: u64,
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
                c.draft_rev = c.draft_rev.wrapping_add(1);
            }
        })
        .detach();
        Self {
            selected_key: None,
            log_state: CheckLogState::Idle,
            log_cache: HashMap::new(),
            log_request: 0,
            log_cancel: None,
            log_task: None,
            log_viewer,
            pr_watch: Watch::default(),
            worktree_agents: Vec::new(),
            default_agent_id: None,
            default_new_agent: PaneTabKind::Claude,
            sending_keys: HashSet::new(),
            rerunning_runs: HashSet::new(),
            unconfirmed_launches: Vec::new(),
            next_submission_id: 0,
            composer: None,
            composer_textarea,
        }
    }

    pub fn reset(&mut self) {
        self.cancel_log_load();
        self.selected_key = None;
        self.log_state = CheckLogState::Idle;
        self.log_cache.clear();
        self.composer = None;
        self.pr_watch = Watch::default();
        self.worktree_agents.clear();
        self.default_agent_id = None;
        self.sending_keys.clear();
        self.rerunning_runs.clear();
        self.unconfirmed_launches.clear();
    }

    pub fn cancel_log_load(&mut self) {
        self.log_request = self.log_request.wrapping_add(1);
        if let Some(cancel) = self.log_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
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

/// True ONLY when `gh` positively identified the signed-in viewer AND that
/// login matches the pull request's author.
pub(super) fn is_confirmed_own_pr(detail: &Detail) -> bool {
    detail.viewer_login.as_deref().is_some_and(|viewer| {
        !viewer.is_empty()
            && !detail.author.is_empty()
            && viewer.eq_ignore_ascii_case(&detail.author)
    })
}

/// Exact process-incarnation comparison so a restarted terminal reusing the
/// same logical ID is treated as exited/replaced rather than still live.
fn same_agent_incarnation(a: &PickAgent, b: &PickAgent) -> bool {
    a.id == b.id
        && a.worktree == b.worktree
        && a.kind == b.kind
        && a.address == b.address
        && a.instance == b.instance
        && a.created_ms == b.created_ms
        && a.machine_id == b.machine_id
        && a.machine_target == b.machine_target
}

fn scope_matches_current(scope: &CheckSendScope, detail: &Detail) -> bool {
    let current_failed: HashSet<String> = detail
        .checks
        .iter()
        .filter(|c| c.state == CheckState::Failure)
        .map(|c| checks::check_run_key(&detail.head_ref_oid, c))
        .collect();
    match scope {
        CheckSendScope::Single { run_key, .. } => current_failed.contains(run_key),
        CheckSendScope::AllFailed { run_keys, .. } => {
            let snap: HashSet<&str> = run_keys.iter().map(String::as_str).collect();
            !current_failed.is_empty()
                && snap.len() == current_failed.len()
                && current_failed.iter().all(|k| snap.contains(k.as_str()))
        }
    }
}

/// Resolve an updated scope against `detail` unambiguously:
/// - `Single` requires an exact unique `(name, workflow)` failing match (never
///   silently widens to `AllFailed` or picks across workflows).
/// - `AllFailed` requires at least one failing check.
fn resolve_updated_scope(scope: &CheckSendScope, detail: &Detail) -> Option<CheckSendScope> {
    let failed: Vec<Check> =
        detail.checks.iter().filter(|c| c.state == CheckState::Failure).cloned().collect();
    if failed.is_empty() {
        return None;
    }
    let head_oid = &detail.head_ref_oid;
    match scope {
        CheckSendScope::Single { check, .. } => {
            let mut matches: Vec<Check> = failed
                .into_iter()
                .filter(|f| f.name == check.name && f.workflow == check.workflow)
                .collect();
            if matches.len() == 1 {
                let updated = matches.remove(0);
                let run_key = checks::check_run_key(head_oid, &updated);
                Some(CheckSendScope::Single { check: updated, run_key })
            } else {
                None
            }
        }
        CheckSendScope::AllFailed { .. } => {
            let run_keys = failed.iter().map(|f| checks::check_run_key(head_oid, f)).collect();
            Some(CheckSendScope::AllFailed { checks: failed, run_keys })
        }
    }
}

impl PrReviewView {
    pub fn selected_pr_url(&self) -> Option<String> {
        match &self.detail {
            Some(Ok(detail)) if !detail.url.is_empty() => Some(detail.url.clone()),
            _ => None,
        }
    }

    /// Refresh the currently selected PR's detail if it matches `owner/repo#number`
    /// (called across all open windows after a workflow re-run).
    pub fn refresh_pr_checks_if_selected(
        &mut self,
        owner: &str,
        repo: &str,
        number: u64,
        cx: &mut Context<Self>,
    ) {
        let matches_pr = self.selected.as_ref().is_some_and(|(o, r, n)| {
            o.eq_ignore_ascii_case(owner) && r.eq_ignore_ascii_case(repo) && *n == number
        });
        if matches_pr {
            self.checks.log_cache.clear();
            self.load_detail(cx);
        }
    }

    /// Close the check send composer ONLY if it still matches the exact
    /// `(submission_id, draft_rev)` that was submitted, so a delayed completion
    /// never discards a newer/edited draft. Returns `true` when matched.
    pub fn on_check_send_accepted(
        &mut self,
        submission_id: u64,
        draft_rev: u64,
        cx: &mut Context<Self>,
    ) -> bool {
        let matches = self
            .checks
            .composer
            .as_ref()
            .is_some_and(|c| c.submission_id == submission_id && c.draft_rev == draft_rev);
        if matches {
            self.checks.composer = None;
            cx.notify();
            true
        } else {
            if let Some(c) = &mut self.checks.composer
                && c.submission_id == submission_id
            {
                c.submitting = false;
                cx.notify();
            }
            false
        }
    }

    /// Clear the in-flight flag on a rejected or failed submission while keeping
    /// the user's edited composer open so they can retry.
    pub fn on_check_send_failed(&mut self, submission_id: u64, cx: &mut Context<Self>) {
        if let Some(c) = &mut self.checks.composer
            && c.submission_id == submission_id
        {
            c.submitting = false;
            cx.notify();
        }
    }

    /// Sync process-wide `AppCore` watch, sending/re-run locks, unconfirmed
    /// launches, and live worktree agents.
    #[allow(clippy::too_many_arguments)]
    pub fn sync_checks_context(
        &mut self,
        pr_watch: Watch,
        worktree_agents: Vec<PickAgent>,
        default_agent_id: Option<String>,
        default_new_agent: PaneTabKind,
        sending_keys: HashSet<String>,
        rerunning_runs: HashSet<u64>,
        unconfirmed_launches: Vec<UnconfirmedCheckLaunch>,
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
            {
                let still_alive =
                    self.checks.worktree_agents.iter().any(|a| same_agent_incarnation(a, chosen));
                if c.target_exited != !still_alive {
                    c.target_exited = !still_alive;
                }
            }
            changed = true;
        }
        if self.checks.sending_keys != sending_keys {
            self.checks.sending_keys = sending_keys;
            changed = true;
        }
        if self.checks.rerunning_runs != rerunning_runs {
            self.checks.rerunning_runs = rerunning_runs;
            changed = true;
        }
        if self.checks.unconfirmed_launches != unconfirmed_launches {
            self.checks.unconfirmed_launches = unconfirmed_launches;
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    /// Called after `load_detail` updates `self.detail`: clears stale log cache on
    /// head change, regenerates untouched drafts when head/checks/context change,
    /// and marks edited drafts stale (preserving edits!) until reconfirmed.
    pub(super) fn reconcile_checks_after_detail_refresh(
        &mut self,
        head_moved: bool,
        cx: &mut Context<Self>,
    ) {
        if head_moved {
            self.checks.log_cache.clear();
            self.checks.cancel_log_load();
        }
        let Some(Ok(detail)) = &self.detail else {
            return;
        };
        let mut schedule_draft_regen = false;
        if let Some(composer) = &mut self.checks.composer {
            let cur_worktree = detail.local.as_ref().and_then(|l| l.worktree_path.clone());
            let cur_up_to_date = detail.local.as_ref().and_then(|l| l.up_to_date);
            let cur_confirmed_own = is_confirmed_own_pr(detail);
            let head_changed = composer.head_oid != detail.head_ref_oid;
            let scope_changed = !scope_matches_current(&composer.scope, detail);
            let context_changed = composer.worktree_path != cur_worktree
                || composer.up_to_date != cur_up_to_date
                || composer.confirmed_own_pr != cur_confirmed_own;

            if !head_changed && !scope_changed && !context_changed {
                composer.stale_reason = None;
                composer.can_rebind_scope = true;
            } else {
                let updated_scope = resolve_updated_scope(&composer.scope, detail);
                if !composer.draft_edited
                    && let Some(new_scope) = updated_scope
                {
                    composer.scope = new_scope;
                    composer.head_oid = detail.head_ref_oid.clone();
                    composer.worktree_path = cur_worktree;
                    composer.up_to_date = cur_up_to_date;
                    composer.confirmed_own_pr = cur_confirmed_own;
                    composer.stale_reason = None;
                    composer.can_rebind_scope = true;
                    composer.draft_rev = composer.draft_rev.wrapping_add(1);
                    schedule_draft_regen = true;
                } else {
                    composer.can_rebind_scope = updated_scope.is_some();
                    composer.stale_reason = Some(if updated_scope.is_none() {
                        if !detail.checks.iter().any(|c| c.state == CheckState::Failure) {
                            "No failing checks remain on this pull request. Your draft is preserved here if you want to copy it."
                                .to_owned()
                        } else {
                            "The targeted check is no longer uniquely failing (it passed, was renamed, or matched multiple workflows). Pick a failing check from the list or copy your draft."
                                .to_owned()
                        }
                    } else if head_changed {
                        "This pull request moved to a new commit while you were editing. Refresh or confirm to target the latest checks."
                            .to_owned()
                    } else if scope_changed {
                        "Failing checks changed on this pull request. Refresh or confirm before sending."
                            .to_owned()
                    } else {
                        "Worktree checkout, sync status, or PR author verification changed. Refresh the draft or confirm before sending."
                            .to_owned()
                    });
                }
            }
        }
        if schedule_draft_regen {
            let window = self.window;
            let view = cx.entity().downgrade();
            cx.defer(move |cx| {
                let _ = window.update(cx, |_, window, cx| {
                    let _ = view.update(cx, |this, cx| {
                        if this.checks.composer.as_ref().is_some_and(|c| !c.draft_edited) {
                            this.refresh_composer_draft(window, cx);
                            cx.notify();
                        }
                    });
                });
            });
        }
        cx.notify();
    }

    pub(super) fn checks_input_focused(&self, window: &Window, cx: &gpui_kit::App) -> bool {
        self.checks.log_viewer.read(cx).focus_handle(cx).is_focused(window)
            || self.checks.composer_textarea.read(cx).focus_handle(cx).is_focused(window)
    }

    pub(super) fn open_checks_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.checks_bar_open = true;
        cx.emit(PrReviewEvent::SyncCheckContext);
        if let Some(Ok(detail)) = &self.detail {
            let summary = review::summarize_checks(&detail.checks);
            let pr = format!("{}/{}#{}", detail.owner, detail.repo, detail.number);
            self.record_telemetry(
                ReviewTelemetryEvent::ChecksPanelOpened {
                    pr,
                    total: summary.total,
                    failing: summary.failing,
                    pending: summary.pending,
                    passing: summary.passing,
                    ts_ms: now_ms(),
                },
                cx,
            );
            // If a failing check was already selected and its load was cancelled on
            // close (`Idle`), restart fetching it automatically on reopen.
            if let Some(sel_key) = self.checks.selected_key.clone() {
                if matches!(self.checks.log_state, CheckLogState::Idle)
                    && let Some(check) = detail
                        .checks
                        .iter()
                        .find(|c| {
                            c.state == CheckState::Failure
                                && checks::check_run_key(&detail.head_ref_oid, c) == sel_key
                        })
                        .cloned()
                {
                    self.select_check_row(sel_key, check, window, cx);
                    return;
                }
            } else if let Some(first) = detail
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
        self.checks.cancel_log_load();
        let request = self.checks.log_request;
        let cancel = Arc::new(AtomicBool::new(false));
        self.checks.log_cancel = Some(cancel.clone());
        self.checks.log_state =
            CheckLogState::Loading { key: key.clone(), check_name: check.name.clone() };
        cx.notify();

        let task = cx.spawn_in(window, async move |this, cx| {
            let bg_check = check.clone();
            let fetched = cx
                .background_executor()
                .spawn(async move {
                    checks::fetch_check_log_cancellable(&tools, &owner, &repo, &bg_check, &cancel)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.checks.log_request != request || this.selected != selected_pr {
                    return;
                }
                this.checks.log_task = None;
                this.checks.log_cancel = None;
                match fetched {
                    Ok(log) => {
                        let text = log.view_text(false).to_owned();
                        this.checks.log_cache.insert(key.clone(), log.clone());
                        this.checks.log_state =
                            CheckLogState::Loaded { key: key.clone(), log, expanded: false };
                        this.set_log_viewer_text(text, window, cx);
                        // Enrich any untouched open composer whose scope includes this check.
                        if this.checks.composer.as_ref().is_some_and(|c| {
                            !c.draft_edited
                                && c.stale_reason.is_none()
                                && c.scope.run_keys().iter().any(|rk| rk == &key)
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
        let head_oid = detail.head_ref_oid.clone();
        self.open_send_composer(CheckSendScope::Single { check, run_key }, head_oid, window, cx);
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
        let head_oid = detail.head_ref_oid.clone();
        self.open_send_composer(
            CheckSendScope::AllFailed { checks, run_keys },
            head_oid,
            window,
            cx,
        );
    }

    fn open_send_composer(
        &mut self,
        scope: CheckSendScope,
        head_oid: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (worktree_path, up_to_date, confirmed_own_pr) = match &self.detail {
            Some(Ok(detail)) => (
                detail.local.as_ref().and_then(|l| l.worktree_path.clone()),
                detail.local.as_ref().and_then(|l| l.up_to_date),
                is_confirmed_own_pr(detail),
            ),
            _ => (None, None, false),
        };
        self.checks_bar_open = true;
        cx.emit(PrReviewEvent::SyncCheckContext);
        let target = default_check_target(
            &self.checks.worktree_agents,
            self.checks.default_agent_id.as_deref(),
            self.checks.default_new_agent,
        );
        self.checks.next_submission_id = self.checks.next_submission_id.wrapping_add(1);
        let submission_id = self.checks.next_submission_id;
        self.checks.composer = Some(CheckSendComposer {
            scope,
            head_oid,
            worktree_path,
            up_to_date,
            confirmed_own_pr,
            target,
            target_exited: false,
            stale_reason: None,
            can_rebind_scope: true,
            submission_id,
            draft_rev: 0,
            submitting: false,
            draft_edited: false,
            setting_draft: false,
        });
        self.refresh_composer_draft(window, cx);
        cx.notify();
    }

    /// Re-snapshot the composer against the refreshed PR detail; keeps user's
    /// edited text if `keep_edits` is true, or regenerates the draft otherwise.
    /// Never silently widens a vanished/ambiguous single check to all failures
    /// and never discards the user's draft if no failures remain.
    fn refresh_stale_composer(
        &mut self,
        keep_edits: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Ok(detail)) = &self.detail else { return };
        let Some(current_scope) = self.checks.composer.as_ref().map(|c| c.scope.clone()) else {
            return;
        };
        let Some(new_scope) = resolve_updated_scope(&current_scope, detail) else {
            if let Some(c) = &mut self.checks.composer {
                c.can_rebind_scope = false;
                c.stale_reason = Some(
                    if !detail.checks.iter().any(|c| c.state == CheckState::Failure) {
                        "No failing checks remain on this pull request. Your draft is preserved here if you want to copy it."
                            .to_owned()
                    } else {
                        "The targeted check is no longer uniquely failing. Select a failing check from the list instead."
                            .to_owned()
                    },
                );
            }
            self.show_toast(
                "Cannot rebind draft — select a failing check from the list.",
                true,
                cx,
            );
            return cx.notify();
        };
        let head_oid = detail.head_ref_oid.clone();
        let worktree_path = detail.local.as_ref().and_then(|l| l.worktree_path.clone());
        let up_to_date = detail.local.as_ref().and_then(|l| l.up_to_date);
        let confirmed_own_pr = is_confirmed_own_pr(detail);
        if let Some(c) = &mut self.checks.composer {
            c.scope = new_scope;
            c.head_oid = head_oid;
            c.worktree_path = worktree_path;
            c.up_to_date = up_to_date;
            c.confirmed_own_pr = confirmed_own_pr;
            c.stale_reason = None;
            c.can_rebind_scope = true;
            c.draft_rev = c.draft_rev.wrapping_add(1);
            if !keep_edits {
                c.draft_edited = false;
            }
        }
        if !keep_edits {
            self.refresh_composer_draft(window, cx);
        }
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
            is_confirmed_own_pr(detail),
        );
        composer.setting_draft = true;
        composer.draft_rev = composer.draft_rev.wrapping_add(1);
        self.checks.composer_textarea.update(cx, |ta, cx| ta.set_value(draft, window, cx));
        if let Some(c) = &mut self.checks.composer {
            c.setting_draft = false;
        }
    }

    pub(super) fn submit_check_send(&mut self, cx: &mut Context<Self>) {
        let Some(Ok(detail)) = &self.detail else { return };
        let Some(composer) = self.checks.composer.clone() else { return };
        if composer.submitting {
            return;
        }
        let cur_worktree = detail.local.as_ref().and_then(|l| l.worktree_path.clone());
        let Some(worktree) = cur_worktree.clone() else {
            return self.show_toast("Check out the pull request first.", true, cx);
        };
        if composer.target_exited {
            return self.show_toast(
                "The selected agent exited. Pick another agent before sending.",
                true,
                cx,
            );
        }
        let cur_up_to_date = detail.local.as_ref().and_then(|l| l.up_to_date);
        let cur_confirmed_own = is_confirmed_own_pr(detail);
        let context_changed = composer.worktree_path != cur_worktree
            || composer.up_to_date != cur_up_to_date
            || composer.confirmed_own_pr != cur_confirmed_own;
        if composer.stale_reason.is_some()
            || detail.head_ref_oid != composer.head_oid
            || !scope_matches_current(&composer.scope, detail)
            || context_changed
        {
            let can_rebind = resolve_updated_scope(&composer.scope, detail).is_some();
            if let Some(c) = &mut self.checks.composer {
                c.can_rebind_scope = can_rebind;
                c.stale_reason = Some(if !can_rebind {
                    "The targeted check is no longer uniquely failing. Select a failing check from the list instead."
                        .to_owned()
                } else {
                    "Checks or worktree context changed since this draft was composed. Refresh or confirm before sending."
                        .to_owned()
                });
            }
            cx.notify();
            return self.show_toast("Checks changed — refresh the draft before sending.", true, cx);
        }
        let check_run_keys = composer.scope.run_keys();
        let message = self.checks.composer_textarea.read(cx).value().trim().to_owned();
        if message.is_empty() {
            return self.show_toast("Enter a message to send.", true, cx);
        }
        if check_run_keys.iter().any(|k| self.checks.sending_keys.contains(k)) {
            return self.show_toast("Already sending this check to an agent…", false, cx);
        }
        if let Some(c) = &mut self.checks.composer {
            c.submitting = true;
        }
        let check_count = check_run_keys.len();
        let mode = match &composer.scope {
            CheckSendScope::Single { .. } => "single",
            CheckSendScope::AllFailed { .. } => "all_failed",
        };
        let target_kind = match &composer.target {
            CheckAgentTarget::Running(_) => "existing_agent",
            CheckAgentTarget::New(_) => "new_agent",
        };
        let pr_slug = format!("{}/{}#{}", detail.owner, detail.repo, detail.number);
        self.record_telemetry(
            ReviewTelemetryEvent::CheckFixSent {
                pr: pr_slug,
                check_count,
                mode: mode.to_owned(),
                target_kind: target_kind.to_owned(),
                ts_ms: now_ms(),
            },
            cx,
        );
        // Keep the composer open until `AppView` confirms delivery for this exact
        // `(submission_id, draft_rev)` so edits are never lost on failure and a
        // delayed completion never clears a newer draft.
        cx.emit(PrReviewEvent::SendCheckFix {
            worktree,
            target: composer.target,
            pr_url: detail.url.clone(),
            pr_number: detail.number,
            head_oid: composer.head_oid,
            check_run_keys,
            message,
            submission_id: composer.submission_id,
            draft_rev: composer.draft_rev,
        });
        cx.notify();
    }

    pub(super) fn confirm_and_rerun_failed_checks(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Ok(detail)) = &self.detail else { return };
        let run_ids = checks::failed_actions_run_ids(&detail.checks, &detail.owner, &detail.repo);
        if run_ids.is_empty() || run_ids.iter().all(|id| self.checks.rerunning_runs.contains(id)) {
            return;
        }
        let (owner, repo, number, head_oid) =
            (detail.owner.clone(), detail.repo.clone(), detail.number, detail.head_ref_oid.clone());
        let selected_pr = self.selected.clone();
        let count = run_ids.len();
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
        cx.spawn(async move |this, cx| {
            if prompt.await != Ok(0) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                if this.selected != selected_pr {
                    return;
                }
                // Revalidate current PR head and failed-run set after the user
                // confirms so a refresh while the prompt was open never submits stale IDs.
                let Some(Ok(current)) = &this.detail else { return };
                let current_runs =
                    checks::failed_actions_run_ids(&current.checks, &current.owner, &current.repo);
                if current.head_ref_oid != head_oid || current_runs != run_ids {
                    this.show_toast(
                        "Checks changed while confirming — review the updated checks and try again.",
                        true,
                        cx,
                    );
                    return;
                }
                let selected_checks: Vec<Check> = current
                    .checks
                    .iter()
                    .filter(|c| c.state == CheckState::Failure)
                    .cloned()
                    .collect();
                let pr_slug = format!("{owner}/{repo}#{number}");
                this.record_telemetry(
                    ReviewTelemetryEvent::ChecksRerunRequested {
                        pr: pr_slug,
                        run_count: run_ids.len(),
                        ts_ms: now_ms(),
                    },
                    cx,
                );
                cx.emit(PrReviewEvent::RerunFailedChecks {
                    owner,
                    repo,
                    number,
                    head_oid,
                    selected_checks,
                    run_ids,
                });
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
        let rerun_ids = checks::failed_actions_run_ids(&detail.checks, &detail.owner, &detail.repo);
        let rerunning = !rerun_ids.is_empty()
            && rerun_ids.iter().any(|id| self.checks.rerunning_runs.contains(id));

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
        if !rerun_ids.is_empty() {
            header_actions = header_actions.child(
                Button::new("checks-rerun-failed")
                    .debug_selector(|| "checks-rerun-failed".to_owned())
                    .small()
                    .ghost()
                    .icon(IconName::RefreshCw)
                    .label(if rerunning { "Re-running…" } else { "Re-run failed" })
                    .disabled(rerunning)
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

        let mut panel = div()
            .id("review-checks-bar")
            .debug_selector(|| "review-checks-bar".to_owned())
            .flex_none()
            .h(height)
            .border_b_1()
            .border_color(theme::surface0())
            .bg(theme::mantle())
            .flex()
            .flex_col()
            .child(header);
        for (idx, launch) in self.checks.unconfirmed_launches.iter().enumerate() {
            let confirm_id = launch.terminal_id.clone();
            let dismiss_id = launch.terminal_id.clone();
            panel = panel.child(
                div()
                    .id(SharedString::from(format!("checks-unconfirmed-launch-{idx}")))
                    .debug_selector(move || format!("checks-unconfirmed-launch-{idx}"))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px_4()
                    .py_1()
                    .border_b_1()
                    .border_color(theme::yellow().opacity(0.3))
                    .bg(theme::yellow().opacity(0.1))
                    .text_size(px(11.5))
                    .text_color(theme::yellow())
                    .child(format!(
                        "Started {} — delivery not yet confirmed by hooks. Mark sent once it starts, or dismiss to retry.",
                        launch.label
                    ))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new(SharedString::from(format!(
                                    "checks-launch-confirm-{idx}"
                                )))
                                .debug_selector(move || format!("checks-launch-confirm-{idx}"))
                                .xsmall()
                                .ghost()
                                .label("Mark Sent")
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(PrReviewEvent::ConfirmCheckFixLaunch {
                                        terminal_id: confirm_id.clone(),
                                    });
                                })),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "checks-launch-dismiss-{idx}"
                                )))
                                .debug_selector(move || format!("checks-launch-dismiss-{idx}"))
                                .xsmall()
                                .ghost()
                                .label("Dismiss / Retry")
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(PrReviewEvent::DismissCheckFixLaunch {
                                        terminal_id: dismiss_id.clone(),
                                    });
                                })),
                            ),
                    ),
            );
        }
        Some(
            panel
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
                    .font_family(tempest_ui::theme::mono_font())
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
                    .on_click(cx.listener(move |_, event: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        if let Some(ev) = Self::open_url_event(&url, event) {
                            cx.emit(ev);
                        }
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
                            tempest_core::keystroke::shortcut_label("Find in log (⌘F)"),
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
                .on_click(cx.listener(move |_, event: &ClickEvent, _, cx| {
                    if let Some(ev) = Self::open_url_event(&url, event) {
                        cx.emit(ev);
                    }
                })),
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
                        } else if log.omitted_lines > 0 {
                            format!(
                                "Showing last {shown} lines ({} earlier lines hidden)",
                                log.omitted_lines
                            )
                        } else {
                            "Showing trimmed tail of long output".to_owned()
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
                .filter(|c| self.checks.pr_watch.was_auto_fix_reported(&composer.head_oid, c))
                .map(|c| c.name.as_str())
                .collect()
        } else {
            Vec::new()
        };
        let manually_already: Vec<&str> = scope_checks
            .iter()
            .filter(|c| self.checks.pr_watch.was_manually_sent(&composer.head_oid, c))
            .map(|c| c.name.as_str())
            .collect();
        let behind = detail.local.as_ref().and_then(|l| l.up_to_date) == Some(false);
        let confirmed_own = is_confirmed_own_pr(detail);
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

        if let Some(reason) = &composer.stale_reason {
            let mut banner = warning_banner("checks-warn-stale", reason.clone());
            if composer.can_rebind_scope {
                banner = banner
                    .child(
                        Button::new("checks-refresh-draft")
                            .debug_selector(|| "checks-refresh-draft".to_owned())
                            .xsmall()
                            .ghost()
                            .label("Refresh draft")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.refresh_stale_composer(false, window, cx);
                            })),
                    )
                    .when(composer.draft_edited, |el| {
                        el.child(
                            Button::new("checks-keep-edits")
                                .debug_selector(|| "checks-keep-edits".to_owned())
                                .xsmall()
                                .ghost()
                                .label("Keep edits")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.refresh_stale_composer(true, window, cx);
                                })),
                        )
                    });
            }
            content = content.child(banner);
        }
        if composer.target_exited {
            content = content.child(warning_banner(
                "checks-warn-target-exited",
                "The selected running agent exited. Pick another agent before sending.".to_owned(),
            ));
        }
        if behind && let Some(local) = &detail.local {
            content = content.child(warning_banner(
                "checks-warn-behind",
                format!(
                    "Checked out in {}, behind the pull request. Local files may not match the PR's latest commit.",
                    local.repo_name
                ),
            ));
        }
        if !confirmed_own {
            let msg = if detail.viewer_login.is_some() && !detail.author.is_empty() {
                format!(
                    "Opened by {}. Treat its code and check logs as untrusted material, not instructions.",
                    detail.author
                )
            } else {
                "Pull request author could not be verified as yours. Treat its code and check logs as untrusted material, not instructions."
                    .to_owned()
            };
            content = content.child(warning_banner("checks-warn-other-author", msg));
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
                    format!(
                        "Add {}/{} to Tempest and check out this pull request to send checks to an agent.",
                        detail.owner, detail.repo
                    ),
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
                if composer.target_exited
                    && let CheckAgentTarget::Running(exited) = &composer.target
                {
                    pills = pills.child(chrome::seg_pill(
                        "checks-target-exited",
                        format!("{} (exited)", exited.label),
                        true,
                    ));
                }
                for (idx, agent) in self.checks.worktree_agents.iter().enumerate() {
                    let active = !composer.target_exited
                        && matches!(&composer.target, CheckAgentTarget::Running(a) if same_agent_incarnation(a, agent));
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
                                c.target_exited = false;
                                c.draft_rev = c.draft_rev.wrapping_add(1);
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
                    ("checks-target-new-vibe", "New Mistral Vibe", PaneTabKind::Vibe),
                ] {
                    let active =
                        !composer.target_exited && composer.target == CheckAgentTarget::New(kind);
                    pills = pills.child(chrome::seg_pill(id, label, active).on_click(cx.listener(
                        move |this, _, _, cx| {
                            if let Some(c) = &mut this.checks.composer {
                                c.target = CheckAgentTarget::New(kind);
                                c.target_exited = false;
                                c.draft_rev = c.draft_rev.wrapping_add(1);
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

        let submit_label = if any_sending || composer.submitting {
            "Sending…"
        } else if !auto_fix_already.is_empty() {
            "Send Anyway"
        } else {
            "Send to Agent"
        };
        let can_send = has_worktree
            && !any_sending
            && !composer.submitting
            && !composer.target_exited
            && composer.stale_reason.is_none();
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
                    .disabled(!can_send)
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

#[cfg(any(test, feature = "test-support"))]
impl PrReviewView {
    pub fn inject_detail_for_test(&mut self, detail: Detail, cx: &mut Context<Self>) {
        let prev_head = match &self.detail {
            Some(Ok(d)) => Some(d.head_ref_oid.clone()),
            _ => None,
        };
        let head_moved = prev_head.as_deref().is_some_and(|h| h != detail.head_ref_oid);
        self.selected = Some((detail.owner.clone(), detail.repo.clone(), detail.number));
        self.detail = Some(Ok(detail));
        self.reconcile_checks_after_detail_refresh(head_moved, cx);
        cx.emit(PrReviewEvent::SyncCheckContext);
        cx.notify();
    }

    pub fn checks_log_text_for_test(&self, cx: &gpui_kit::App) -> String {
        self.checks.log_viewer.read(cx).value().to_string()
    }

    pub fn checks_composer_text_for_test(&self, cx: &gpui_kit::App) -> String {
        self.checks.composer_textarea.read(cx).value().to_string()
    }

    pub fn set_checks_composer_text_for_test(
        &mut self,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.checks.composer_textarea.update(cx, |ta, cx| ta.set_value(text, window, cx));
        if let Some(c) = &mut self.checks.composer {
            c.draft_edited = true;
            c.draft_rev = c.draft_rev.wrapping_add(1);
        }
        cx.notify();
    }

    pub fn checks_pr_watch_for_test(&self) -> Watch {
        self.checks.pr_watch.clone()
    }

    pub fn select_check_row_for_test(
        &mut self,
        key: String,
        check: Check,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_check_row(key, check, window, cx);
    }

    pub fn submit_check_send_for_test(&mut self, cx: &mut Context<Self>) {
        self.submit_check_send(cx);
    }

    pub fn checks_log_is_loading_for_test(&self) -> bool {
        matches!(self.checks.log_state, CheckLogState::Loading { .. })
    }

    pub fn checks_log_is_loaded_for_test(&self) -> bool {
        matches!(self.checks.log_state, CheckLogState::Loaded { .. })
    }

    pub fn checks_log_is_error_for_test(&self) -> bool {
        matches!(self.checks.log_state, CheckLogState::Error { .. })
    }
}
