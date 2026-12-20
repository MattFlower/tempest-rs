//! PR Triage view: shows pull requests assigned to or awaiting review from the
//! user, classifies each into **Straightforward** or **Needs Human Review**
//! with a short explanation of why, and provides direct **Approve** and
//! **Open in PR Review** buttons.
//!
//! All `gh` queries, diff fetches, cache I/O, and headless agent runs execute
//! on background threads; the main thread only paints and dispatches.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::{Disableable, Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable, Hsla,
    KeyDownEvent, ScrollHandle, SharedString, Window, div, px,
};
use tempest_core::attention::elapsed;
use tempest_core::config::{AppConfig, PathResolver, Paths};
use tempest_core::pr::Tools;
use tempest_core::pr::review::{
    self, AgingTier, ChecksRollup, DetailState, ListScope, Mergeable, PrTriage,
};
use tempest_core::pr::triage::{
    self, ApproveError, DEFAULT_MAX_STRAIGHTFORWARD_FILES, DEFAULT_MAX_STRAIGHTFORWARD_LINES,
    PrTriageConfig, TriageClassification, TriagePr, TriageSource, TriageVerdict,
};
use tempest_core::pr::understanding::{
    AgentContext, CommandRunner, ProcessRunner, ReviewAgentKind,
};
use tempest_core::secrets::{MacKeychain, SecretStore};
use tempest_core::time::{now_ms, parse_iso8601};

use tempest_ui::theme;

/// How long a fetched list is considered fresh when re-opening PR Triage.
const LIST_FRESH: Duration = Duration::from_secs(60);
const TOAST_TIME: Duration = Duration::from_secs(4);
/// Maximum concurrent headless agent classifications in flight.
const MAX_CONCURRENT_TRIAGE: usize = 3;

pub type TriagePrRef = (String, String, u64);

/// Events emitted from [`PrTriageView`] to `AppView`.
pub enum PrTriageEvent {
    /// Switch to PR Review and open this pull request for deeper inspection.
    OpenInPrReview(TriagePrRef),
    /// Switch to PR Review without selecting a specific PR.
    OpenPrReview,
    /// Open a pull request address in a Tempest browser tab.
    OpenUrl(String),
    /// Open a pull request address in the system default browser (⌘-click).
    OpenExternally(String),
    /// Persist updated PR Triage setup in `config.json`.
    SaveConfig(PrTriageConfig),
    /// Persist the shared "Last 7 days" scope toggle (`prReviewRecentOnly`).
    SetRecentOnly(bool),
    /// Close the PR Triage overlay.
    Close,
}

/// Classification lifecycle for one pull request in the triage queue.
#[derive(Clone, Debug)]
pub enum EntryStatus {
    Queued,
    Analyzing,
    Classified(Box<TriageVerdict>),
    Failed(String),
}

/// One pull request card in [`PrTriageView`].
#[derive(Clone, Debug)]
pub struct TriageEntry {
    pub item: TriagePr,
    pub meta: Option<PrTriage>,
    pub detail_state: Option<DetailState>,
    pub status: EntryStatus,
    pub version: u64,
    pub approving: bool,
    pub approved_now: bool,
    pub force_refresh: bool,
}

impl TriageEntry {
    fn key(&self) -> TriagePrRef {
        self.item.key()
    }

    fn key_lower(&self) -> (String, String, u64) {
        (
            self.item.pr.owner.to_ascii_lowercase(),
            self.item.pr.repo.to_ascii_lowercase(),
            self.item.pr.number,
        )
    }

    fn is_closed_or_merged(&self) -> bool {
        matches!(self.detail_state, Some(DetailState::Closed | DetailState::Merged))
    }

    fn is_approved(&self, viewer_login: Option<&str>) -> bool {
        if self.approved_now {
            return true;
        }
        // GitHub's `user-review-requested:@me` query only returns PRs where a
        // review request for the viewer is still active (e.g. after a re-review
        // request on an earlier APPROVED PR). Treat an active direct review
        // request as needing review rather than already approved.
        if self.item.sources.contains(&TriageSource::ReviewRequested) {
            return false;
        }
        if let EntryStatus::Classified(verdict) = &self.status
            && verdict.facts.already_approved_by_viewer
        {
            return true;
        }
        if let (Some(viewer), Some(meta)) = (viewer_login, &self.meta)
            && meta.approved_by.iter().any(|login| login.eq_ignore_ascii_case(viewer))
        {
            return true;
        }
        false
    }
}

pub struct PrTriageView {
    tools: Tools,
    paths: Paths,
    config: AppConfig,
    triage_config: PrTriageConfig,
    runner: Arc<dyn CommandRunner>,
    /// Installed headless review agents resolved off the main thread.
    available_agents: Vec<ReviewAgentKind>,
    agents_resolved: bool,
    /// PRs currently in the triage queue.
    entries: Vec<TriageEntry>,
    viewer_login: Option<String>,
    loading_list: bool,
    list_error: Option<String>,
    last_fetched: Option<Instant>,
    list_request: u64,
    triage_generation: u64,
    /// Number of background classification tasks currently executing (including
    /// any superseded by a newer generation), so `MAX_CONCURRENT_TRIAGE` is
    /// strictly respected across rapid reconfigurations.
    active_tasks: usize,
    /// Inline Setup panel state.
    setup_open: bool,
    area_input: Entity<TextareaState>,
    criteria_input: Entity<TextareaState>,
    max_lines_input: Entity<InputState>,
    max_files_input: Entity<InputState>,
    draft_agent: Option<ReviewAgentKind>,
    /// Show/hide the Approved section at the bottom.
    show_approved: bool,
    scroll: ScrollHandle,
    focus: FocusHandle,
    toast: Option<(String, bool)>,
    toast_count: u64,
}

impl EventEmitter<PrTriageEvent> for PrTriageView {}

impl Focusable for PrTriageView {
    fn focus_handle(&self, _: &gpui_kit::App) -> FocusHandle {
        self.focus.clone()
    }
}

fn agent_secrets() -> Option<MacKeychain> {
    MacKeychain::from_env().ok()
}

fn relative_age(iso: &str, now: u64) -> String {
    match parse_iso8601(iso) {
        Some(ms) if ms >= 0 => elapsed(ms as u64, now),
        _ => String::new(),
    }
}

impl PrTriageView {
    pub fn new(
        tools: Tools,
        paths: Paths,
        config: AppConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let triage_config = config.pr_triage.clone().unwrap_or_default();
        let area_input = cx.new(|cx| {
            TextareaState::new(window, cx).placeholder(
                "Describe the areas, folders, services, or domains you own — e.g. \"I own the billing UI under apps/web/billing/ and shared formatters. I do not own auth, migrations, or Terraform.\"",
            )
        });
        let criteria_input = cx.new(|cx| {
            TextareaState::new(window, cx).placeholder(
                "Optional: extra rules for what needs human review vs what is straightforward…",
            )
        });
        let max_lines_input = cx.new(|cx| InputState::new(window, cx).placeholder("200"));
        let max_files_input = cx.new(|cx| InputState::new(window, cx).placeholder("8"));

        let mut view = Self {
            tools,
            paths,
            config,
            triage_config,
            runner: Arc::new(ProcessRunner),
            available_agents: Vec::new(),
            agents_resolved: false,
            entries: Vec::new(),
            viewer_login: None,
            loading_list: false,
            list_error: None,
            last_fetched: None,
            list_request: 0,
            triage_generation: 0,
            active_tasks: 0,
            setup_open: false,
            area_input,
            criteria_input,
            max_lines_input,
            max_files_input,
            draft_agent: None,
            show_approved: true,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            toast: None,
            toast_count: 0,
        };
        view.sync_setup_inputs(window, cx);
        view.resolve_agents(cx);
        view
    }

    /// Replace the headless agent command runner (for tests).
    pub fn with_runner(mut self, runner: Arc<dyn CommandRunner>) -> Self {
        self.runner = runner;
        self
    }

    /// Called whenever PR Triage is brought into view.
    pub fn shown(&mut self, cx: &mut Context<Self>) {
        if !self.agents_resolved || self.available_agents.is_empty() {
            self.resolve_agents(cx);
        }
        let stale = self.last_fetched.is_none_or(|t| t.elapsed() >= LIST_FRESH);
        if stale && !self.loading_list {
            self.refresh(cx);
        }
    }

    /// Apply updated `AppConfig` (e.g. edited from Settings).
    pub fn set_config(&mut self, config: &AppConfig, window: &mut Window, cx: &mut Context<Self>) {
        if self.config == *config {
            return;
        }
        let old_setup_hash = self.triage_config.setup_hash();
        let old_team = self.triage_config.should_include_team_reviews();
        let old_recent = self.config.pr_review_recent_only == Some(true);
        let old_ignored = self.config.pr_review_ignored_repos.clone();
        let old_hide_drafts = self.triage_config.should_hide_drafts();
        let old_agent = self.triage_config.agent;
        let tools_changed = self.config.gh_path != config.gh_path
            || self.config.git_path != config.git_path
            || self.config.jj_path != config.jj_path;
        let agent_paths_changed = self.config.claude_path != config.claude_path
            || self.config.codex_path != config.codex_path
            || self.config.antigravity_path != config.antigravity_path;

        self.config = config.clone();
        self.triage_config = config.pr_triage.clone().unwrap_or_default();

        if tools_changed {
            self.tools = Tools::new(&self.config, &PathResolver::default());
        }
        if agent_paths_changed || self.available_agents.is_empty() {
            self.resolve_agents(cx);
        }

        if !self.setup_open {
            self.sync_setup_inputs(window, cx);
        }

        let scope_changed = old_team != self.triage_config.should_include_team_reviews()
            || old_recent != (self.config.pr_review_recent_only == Some(true))
            || old_ignored != self.config.pr_review_ignored_repos;
        let agent_changed = old_agent != self.triage_config.agent;
        let setup_changed = old_setup_hash != self.triage_config.setup_hash() || agent_changed;

        if scope_changed {
            // Immediately drop newly excluded repositories and invalidate any
            // in-flight fetch started under the older scope.
            let scope = self.list_scope();
            self.entries.retain(|entry| scope.admits(&entry.item.pr));
            self.list_request = self.list_request.wrapping_add(1);
            if setup_changed {
                self.triage_generation = self.triage_generation.wrapping_add(1);
                for entry in &mut self.entries {
                    if !entry.is_approved(self.viewer_login.as_deref()) {
                        entry.version = entry.version.wrapping_add(1);
                        entry.status = EntryStatus::Queued;
                        entry.force_refresh = agent_changed;
                    }
                }
            }
            if self.loading_list || self.last_fetched.is_some() {
                self.refresh(cx);
            }
        } else if setup_changed {
            self.requeue_all(agent_changed, cx);
        } else if old_hide_drafts != self.triage_config.should_hide_drafts() {
            self.pump_queue(cx);
        }
        cx.notify();
    }

    /// Refresh the list of assigned & review-requested PRs from GitHub.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.available_agents.is_empty() {
            self.resolve_agents(cx);
        }
        self.list_request = self.list_request.wrapping_add(1);
        let request = self.list_request;
        self.loading_list = true;
        self.list_error = None;
        cx.notify();

        let tools = self.tools.clone();
        let scope = self.list_scope();
        let include_team = self.triage_config.should_include_team_reviews();

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let list = triage::fetch_triage_prs(&tools, &scope, include_team);
                    let refs: Vec<TriagePrRef> = list.prs.iter().map(TriagePr::key).collect();
                    let meta = if refs.is_empty() {
                        HashMap::new()
                    } else {
                        review::fetch_triage_batch(&tools, &refs)
                    };
                    (list, meta)
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                if this.list_request != request {
                    return;
                }
                let (list, meta_map) = result;
                this.loading_list = false;
                if list.error.is_none() {
                    this.last_fetched = Some(Instant::now());
                }
                let viewer_changed = match (&this.viewer_login, &list.viewer_login) {
                    (Some(old), Some(new)) => !old.eq_ignore_ascii_case(new),
                    _ => false,
                };
                this.viewer_login = list.viewer_login.or_else(|| this.viewer_login.clone());
                let failed_sources = list.failed_sources;
                this.list_error = list.error;

                let total_queries = if include_team { 3 } else { 2 };
                // Only keep the whole prior list when EVERY query failed and the
                // signed-in account has not changed.
                if failed_sources.len() >= total_queries
                    && !viewer_changed
                    && list.prs.is_empty()
                    && !this.entries.is_empty()
                {
                    cx.notify();
                    return;
                }

                let scope = this.list_scope();
                let viewer = this.viewer_login.clone();
                // Preserve already-classified verdicts when PR metadata & checks haven't changed.
                let mut existing: HashMap<(String, String, u64), TriageEntry> =
                    this.entries.drain(..).map(|entry| (entry.key_lower(), entry)).collect();
                let current_setup_hash = this.triage_config.setup_hash();

                let mut next_entries: Vec<TriageEntry> = list
                    .prs
                    .into_iter()
                    .filter(|item| scope.admits(&item.pr))
                    .map(|mut item| {
                        let key_lower = (
                            item.pr.owner.to_ascii_lowercase(),
                            item.pr.repo.to_ascii_lowercase(),
                            item.pr.number,
                        );
                        let meta = meta_map.get(&item.key()).cloned();
                        if let Some(mut prev) = existing.remove(&key_lower) {
                            let updated_changed = prev.item.pr.updated_at != item.pr.updated_at;
                            // Preserve sources whose query failed on this refresh so a
                            // partial failure never drops an active direct review request.
                            for prior_source in &prev.item.sources {
                                if failed_sources.contains(prior_source)
                                    && !item.sources.contains(prior_source)
                                {
                                    item.sources.push(*prior_source);
                                }
                            }
                            let prev_re_requested =
                                item.sources.contains(&TriageSource::ReviewRequested);
                            let fresh_meta = meta.clone();
                            let prev_meta = prev.meta.clone();
                            prev.item = item;
                            prev.meta = meta.or(prev.meta);

                            // Clear session approval if the PR updated, the signed-in account
                            // changed, or GitHub reports a dismissed approval / active re-review.
                            if updated_changed || viewer_changed {
                                prev.approved_now = false;
                            } else if let (Some(v_login), Some(m)) =
                                (viewer.as_deref(), &fresh_meta)
                                && prev_re_requested
                                && !m.approved_by.iter().any(|l| l.eq_ignore_ascii_case(v_login))
                            {
                                prev.approved_now = false;
                            }

                            let meta_disagrees_with_verdict = |v: &TriageVerdict| -> bool {
                                let Some(m) = &fresh_meta else {
                                    return false;
                                };
                                let checks_changed = m.checks.is_some_and(|c| c != v.facts.checks);
                                let mergeable_changed = m.mergeable != Mergeable::Unknown
                                    && m.mergeable != v.facts.mergeable;
                                checks_changed || mergeable_changed
                            };
                            let meta_changed_since_prev = match (&prev_meta, &fresh_meta) {
                                (Some(old), Some(new)) => {
                                    (new.checks.is_some() && new.checks != old.checks)
                                        || (new.mergeable != Mergeable::Unknown
                                            && new.mergeable != old.mergeable)
                                }
                                (None, Some(new)) => {
                                    new.checks == Some(ChecksRollup::Failing)
                                        || new.mergeable == Mergeable::Conflicting
                                }
                                _ => false,
                            };

                            let verdict_stale = match &prev.status {
                                EntryStatus::Classified(v) => {
                                    updated_changed
                                        || viewer_changed
                                        || v.setup_hash != current_setup_hash
                                        || meta_disagrees_with_verdict(v)
                                }
                                EntryStatus::Failed(_) => true,
                                EntryStatus::Analyzing => {
                                    updated_changed || viewer_changed || meta_changed_since_prev
                                }
                                EntryStatus::Queued => false,
                            };
                            if verdict_stale {
                                prev.version = prev.version.wrapping_add(1);
                                prev.status = EntryStatus::Queued;
                                prev.force_refresh = false;
                            }
                            prev
                        } else {
                            TriageEntry {
                                item,
                                meta,
                                detail_state: None,
                                status: EntryStatus::Queued,
                                version: 0,
                                approving: false,
                                approved_now: false,
                                force_refresh: false,
                            }
                        }
                    })
                    .collect();

                // On partial search failure, keep prior cards that belonged to a failed source
                // (unless the GitHub account changed).
                if !failed_sources.is_empty() && !viewer_changed {
                    for (_, prev) in existing {
                        if scope.admits(&prev.item.pr)
                            && prev.item.sources.iter().any(|s| failed_sources.contains(s))
                        {
                            next_entries.push(prev);
                        }
                    }
                    next_entries.sort_by(|a, b| b.item.pr.updated_at.cmp(&a.item.pr.updated_at));
                }

                this.entries = next_entries;
                this.pump_queue(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn list_scope(&self) -> ListScope {
        let ignored = self.config.pr_review_ignored_repos.as_deref().unwrap_or(&[]);
        let recent_only = self.config.pr_review_recent_only == Some(true);
        ListScope::new(ignored, recent_only, now_ms())
    }

    fn resolve_agents(&mut self, cx: &mut Context<Self>) {
        let config = self.config.clone();
        cx.spawn(async move |this, cx| {
            let agents = cx
                .background_executor()
                .spawn(async move {
                    let resolver = PathResolver::default();
                    ReviewAgentKind::available_agents(&config, &resolver)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.available_agents = agents;
                this.agents_resolved = true;
                this.pump_queue(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn effective_agent(&self) -> Option<ReviewAgentKind> {
        // When the user explicitly chose an agent, never silently send PR
        // contents to a different provider if that binary is unavailable.
        if let Some(explicit) = self.triage_config.agent {
            return self.available_agents.contains(&explicit).then_some(explicit);
        }
        self.available_agents.first().copied()
    }

    fn requeue_all(&mut self, force_refresh: bool, cx: &mut Context<Self>) {
        self.triage_generation = self.triage_generation.wrapping_add(1);
        for entry in &mut self.entries {
            if !entry.is_approved(self.viewer_login.as_deref()) {
                entry.version = entry.version.wrapping_add(1);
                entry.status = EntryStatus::Queued;
                entry.force_refresh = force_refresh;
            }
        }
        self.pump_queue(cx);
        cx.notify();
    }

    fn retriage_one(&mut self, target: TriagePrRef, cx: &mut Context<Self>) {
        for entry in &mut self.entries {
            if entry.key() == target {
                entry.version = entry.version.wrapping_add(1);
                entry.status = EntryStatus::Queued;
                entry.force_refresh = true;
                break;
            }
        }
        self.pump_queue(cx);
        cx.notify();
    }

    fn pump_queue(&mut self, cx: &mut Context<Self>) {
        if !self.agents_resolved {
            return;
        }
        let Some(agent) = self.effective_agent() else {
            return;
        };
        let hide_drafts = self.triage_config.should_hide_drafts();
        let scope = self.list_scope();
        let viewer = self.viewer_login.clone();
        let mut slots = MAX_CONCURRENT_TRIAGE.saturating_sub(self.active_tasks);
        if slots == 0 {
            return;
        }

        let generation = self.triage_generation;
        for entry in &mut self.entries {
            if slots == 0 {
                break;
            }
            if !matches!(entry.status, EntryStatus::Queued) {
                continue;
            }
            if !scope.admits(&entry.item.pr) {
                continue;
            }
            if hide_drafts && entry.item.pr.is_draft {
                continue;
            }
            if entry.is_approved(viewer.as_deref()) && !entry.force_refresh {
                continue;
            }

            entry.status = EntryStatus::Analyzing;
            let entry_version = entry.version;
            let force_refresh = std::mem::take(&mut entry.force_refresh);
            let target = entry.key();
            slots -= 1;
            self.active_tasks += 1;

            let tools = self.tools.clone();
            let paths = self.paths.clone();
            let app_config = self.config.clone();
            let triage_config = self.triage_config.clone();
            let runner = Arc::clone(&self.runner);
            let cwd = PathBuf::from(&app_config.worktree_root);

            let bg_target = target.clone();
            cx.spawn(async move |this, cx| {
                let outcome = cx
                    .background_executor()
                    .spawn(async move {
                        let resolver = PathResolver::default();
                        let secrets = agent_secrets();
                        let context = AgentContext {
                            config: &app_config,
                            resolver: &resolver,
                            secrets: secrets.as_ref().map(|s| s as &dyn SecretStore),
                            runner: runner.as_ref(),
                        };
                        let effective_cwd = if cwd.is_dir() { cwd } else { std::env::temp_dir() };
                        triage::triage_pr_live(
                            &tools,
                            &paths,
                            &bg_target.0,
                            &bg_target.1,
                            bg_target.2,
                            &triage_config,
                            agent,
                            &context,
                            &effective_cwd,
                            force_refresh,
                        )
                    })
                    .await;

                let _ = this.update(cx, |this, cx| {
                    this.active_tasks = this.active_tasks.saturating_sub(1);
                    if this.triage_generation == generation
                        && let Some(entry) = this.entries.iter_mut().find(|e| e.key() == target)
                        && entry.version == entry_version
                    {
                        match outcome {
                            Ok((detail, verdict)) => {
                                if detail.viewer_login.is_some() && this.viewer_login.is_none() {
                                    this.viewer_login = detail.viewer_login;
                                }
                                entry.item.pr.is_draft = detail.state == DetailState::Draft;
                                entry.detail_state = Some(detail.state);
                                // Guard against a refresh that arrived mid-analysis with a
                                // newer failing CI or conflict signal than the verdict saw.
                                let live_conflict = entry.meta.as_ref().is_some_and(|m| {
                                    (m.checks == Some(ChecksRollup::Failing)
                                        && verdict.facts.checks != ChecksRollup::Failing)
                                        || (m.mergeable == Mergeable::Conflicting
                                            && verdict.facts.mergeable != Mergeable::Conflicting)
                                });
                                if live_conflict {
                                    entry.version = entry.version.wrapping_add(1);
                                    entry.status = EntryStatus::Queued;
                                    entry.force_refresh = false;
                                } else {
                                    entry.status = EntryStatus::Classified(Box::new(verdict));
                                }
                            }
                            Err(err) => {
                                entry.status = EntryStatus::Failed(err);
                            }
                        }
                    }
                    this.pump_queue(cx);
                    cx.notify();
                });
            })
            .detach();
        }
    }

    fn approve_pr(&mut self, target: TriagePrRef, cx: &mut Context<Self>) {
        let Some(entry) = self.entries.iter_mut().find(|e| e.key() == target) else {
            return;
        };
        if entry.approving || entry.item.pr.is_draft || entry.is_closed_or_merged() {
            return;
        }
        let Some(expected_head_oid) = (match &entry.status {
            EntryStatus::Classified(v) if review::is_commit_oid(&v.head_oid) => {
                Some(v.head_oid.clone())
            }
            _ => None,
        }) else {
            return;
        };
        let approve_version = entry.version;
        entry.approving = true;
        cx.notify();

        let tools = self.tools.clone();
        let (owner, repo, number) = target.clone();
        let slug = format!("{owner}/{repo}#{number}");

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    triage::approve_pr_at_commit(
                        &tools,
                        &owner,
                        &repo,
                        number,
                        Some(expected_head_oid.as_str()),
                    )
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                let mut version_matched = false;
                if let Some(entry) = this.entries.iter_mut().find(|e| e.key() == target) {
                    entry.approving = false;
                    version_matched = entry.version == approve_version;
                    if result.is_ok() && version_matched {
                        entry.approved_now = true;
                    }
                }
                match result {
                    Ok(()) if version_matched => {
                        this.show_toast(format!("Approved {slug}"), false, cx)
                    }
                    Ok(()) => this.show_toast(
                        format!(
                            "Approved {slug} at its prior commit, but the PR has since updated."
                        ),
                        false,
                        cx,
                    ),
                    Err(ApproveError::HeadMoved) => {
                        this.show_toast(
                            format!(
                                "{slug} received new commits since it was triaged — re-analyzing…"
                            ),
                            true,
                            cx,
                        );
                        this.retriage_one(target, cx);
                    }
                    Err(ApproveError::Failed(err)) => {
                        this.show_toast(format!("Could not approve {slug}: {err}"), true, cx)
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn sync_setup_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let area = self.triage_config.area_of_responsibility.clone();
        let criteria = self.triage_config.extra_criteria.clone().unwrap_or_default();
        let max_lines = self
            .triage_config
            .max_straightforward_lines
            .unwrap_or(DEFAULT_MAX_STRAIGHTFORWARD_LINES)
            .to_string();
        let max_files = self
            .triage_config
            .max_straightforward_files
            .unwrap_or(DEFAULT_MAX_STRAIGHTFORWARD_FILES)
            .to_string();
        self.draft_agent = self.triage_config.agent;

        self.area_input.update(cx, |state, cx| state.set_value(&area, window, cx));
        self.criteria_input.update(cx, |state, cx| state.set_value(&criteria, window, cx));
        self.max_lines_input.update(cx, |state, cx| state.set_value(&max_lines, window, cx));
        self.max_files_input.update(cx, |state, cx| state.set_value(&max_files, window, cx));
    }

    fn toggle_setup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.setup_open = !self.setup_open;
        if self.setup_open {
            self.sync_setup_inputs(window, cx);
        }
        cx.notify();
    }

    fn save_setup(&mut self, cx: &mut Context<Self>) {
        let area = self.area_input.read(cx).value().to_string();
        let criteria = self.criteria_input.read(cx).value().to_string();
        let lines_raw = self.max_lines_input.read(cx).value().to_string();
        let files_raw = self.max_files_input.read(cx).value().to_string();

        let parse_limit =
            |raw: &str, label: &str, default_val: u32| -> Result<Option<u32>, String> {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Ok(None);
                }
                match trimmed.parse::<u32>() {
                    Ok(v) if v == default_val => Ok(None),
                    Ok(v) => Ok(Some(v)),
                    Err(_) => Err(format!("{label} must be a whole number (0 to disable).")),
                }
            };

        let max_lines =
            match parse_limit(&lines_raw, "Max logic lines", DEFAULT_MAX_STRAIGHTFORWARD_LINES) {
                Ok(v) => v,
                Err(msg) => {
                    self.show_toast(msg, true, cx);
                    return;
                }
            };
        let max_files =
            match parse_limit(&files_raw, "Max files", DEFAULT_MAX_STRAIGHTFORWARD_FILES) {
                Ok(v) => v,
                Err(msg) => {
                    self.show_toast(msg, true, cx);
                    return;
                }
            };

        let old_hash = self.triage_config.setup_hash();
        let old_agent = self.triage_config.agent;
        let next = PrTriageConfig {
            area_of_responsibility: area.trim().to_owned(),
            extra_criteria: {
                let trimmed = criteria.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            },
            max_straightforward_lines: max_lines,
            max_straightforward_files: max_files,
            agent: self.draft_agent,
            include_team_reviews: self.triage_config.include_team_reviews,
            hide_drafts: self.triage_config.hide_drafts,
        };

        self.triage_config = next.clone();
        self.setup_open = false;
        cx.emit(PrTriageEvent::SaveConfig(next));
        self.show_toast("Saved triage setup".to_owned(), false, cx);

        let agent_changed = self.triage_config.agent != old_agent;
        if self.triage_config.setup_hash() != old_hash || agent_changed {
            self.requeue_all(agent_changed, cx);
        }
        cx.notify();
    }

    fn toggle_team_reviews(&mut self, cx: &mut Context<Self>) {
        let next_on = !self.triage_config.should_include_team_reviews();
        self.triage_config.include_team_reviews = next_on.then_some(true);
        cx.emit(PrTriageEvent::SaveConfig(self.triage_config.clone()));
        self.refresh(cx);
    }

    fn toggle_hide_drafts(&mut self, cx: &mut Context<Self>) {
        let next_on = !self.triage_config.should_hide_drafts();
        self.triage_config.hide_drafts = next_on.then_some(true);
        cx.emit(PrTriageEvent::SaveConfig(self.triage_config.clone()));
        self.pump_queue(cx);
        cx.notify();
    }

    fn toggle_recent_only(&mut self, cx: &mut Context<Self>) {
        let next_on = self.config.pr_review_recent_only != Some(true);
        self.config.pr_review_recent_only = Some(next_on);
        cx.emit(PrTriageEvent::SetRecentOnly(next_on));
        self.refresh(cx);
    }

    fn cycle_agent(&mut self, cx: &mut Context<Self>) {
        if self.available_agents.len() <= 1 {
            return;
        }
        let current = self.effective_agent();
        let next = match current.and_then(|c| self.available_agents.iter().position(|a| *a == c)) {
            Some(idx) => self.available_agents[(idx + 1) % self.available_agents.len()],
            None => self.available_agents[0],
        };
        self.triage_config.agent = Some(next);
        self.draft_agent = Some(next);
        cx.emit(PrTriageEvent::SaveConfig(self.triage_config.clone()));
        self.requeue_all(true, cx);
    }

    fn show_toast(&mut self, text: String, is_error: bool, cx: &mut Context<Self>) {
        self.toast_count = self.toast_count.wrapping_add(1);
        let id = self.toast_count;
        self.toast = Some((text, is_error));
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(TOAST_TIME).await;
            let _ = this.update(cx, |this, cx| {
                if this.toast_count == id {
                    this.toast = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn open_url_event(url: &str, event: &ClickEvent) -> Option<PrTriageEvent> {
        let safe = tempest_core::pr::checks::safe_http_url(url)?.to_owned();
        Some(if tempest_ui::keys::command_held(&event.modifiers()) {
            PrTriageEvent::OpenExternally(safe)
        } else {
            PrTriageEvent::OpenUrl(safe)
        })
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "escape" && self.setup_open {
            self.setup_open = false;
            cx.notify();
        }
    }

    // --- Test Helpers ---

    /// Seed entries directly without touching GitHub or a headless agent (tests only).
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_test_entries(
        &mut self,
        entries: Vec<TriageEntry>,
        viewer_login: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.entries = entries;
        self.viewer_login = viewer_login;
        self.loading_list = false;
        self.list_error = None;
        self.last_fetched = Some(Instant::now());
        self.agents_resolved = true;
        self.available_agents = vec![ReviewAgentKind::Claude];
        cx.notify();
    }

    /// Expose entries for assertions in GPUI harness tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn entries(&self) -> &[TriageEntry] {
        &self.entries
    }

    /// Expose whether the Setup panel is open (for tests).
    #[cfg(any(test, feature = "test-support"))]
    pub fn is_setup_open(&self) -> bool {
        self.setup_open
    }

    /// Expose the current triage config (for tests).
    #[cfg(any(test, feature = "test-support"))]
    pub fn triage_config(&self) -> &PrTriageConfig {
        &self.triage_config
    }

    /// Trigger Setup save programmatically (for tests).
    #[cfg(any(test, feature = "test-support"))]
    pub fn test_save_setup(
        &mut self,
        area: &str,
        criteria: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.area_input.update(cx, |s, cx| s.set_value(area, window, cx));
        self.criteria_input.update(cx, |s, cx| s.set_value(criteria, window, cx));
        self.save_setup(cx);
    }

    // --- Rendering ---

    fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let hide_drafts = self.triage_config.should_hide_drafts();
        let viewer = self.viewer_login.as_deref();
        let mut straightforward = 0usize;
        let mut needs_review = 0usize;
        let mut analyzing = 0usize;

        let has_agent = self.effective_agent().is_some();
        for entry in &self.entries {
            if hide_drafts && entry.item.pr.is_draft {
                continue;
            }
            if entry.is_approved(viewer) || entry.is_closed_or_merged() {
                continue;
            }
            match &entry.status {
                EntryStatus::Classified(v) => match v.classification {
                    TriageClassification::Straightforward => straightforward += 1,
                    TriageClassification::NeedsHumanReview => needs_review += 1,
                },
                EntryStatus::Analyzing => analyzing += 1,
                EntryStatus::Queued if has_agent => analyzing += 1,
                EntryStatus::Queued | EntryStatus::Failed(_) => {}
            }
        }

        let team_on = self.triage_config.should_include_team_reviews();
        let recent_on = self.config.pr_review_recent_only == Some(true);
        let area_set = self.triage_config.has_area_configured();
        let agent_label = self
            .effective_agent()
            .map(|a| a.display_name().to_owned())
            .unwrap_or_else(|| "No agent".to_owned());

        div()
            .w_full()
            .px_4()
            .py_2p5()
            .border_b_1()
            .border_color(theme::surface0())
            .bg(theme::mantle())
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .child(
                        Icon::new(IconName::ListChecks)
                            .with_size(px(16.))
                            .text_color(theme::blue()),
                    )
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .child("PR Triage"),
                    )
                    .when(straightforward > 0, |row| {
                        row.child(count_badge(
                            format!("{straightforward} straightforward"),
                            theme::green(),
                        ))
                    })
                    .when(needs_review > 0, |row| {
                        row.child(count_badge(
                            format!("{needs_review} need review"),
                            theme::yellow(),
                        ))
                    })
                    .when(analyzing > 0, |row| {
                        row.child(count_badge(format!("{analyzing} analyzing…"), theme::blue()))
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1p5()
                    .child(filter_pill(
                        "triage-filter-team",
                        "Team reviews",
                        team_on,
                        cx.listener(|this, _, _, cx| this.toggle_team_reviews(cx)),
                    ))
                    .child(filter_pill(
                        "triage-filter-drafts",
                        "Hide drafts",
                        hide_drafts,
                        cx.listener(|this, _, _, cx| this.toggle_hide_drafts(cx)),
                    ))
                    .child(filter_pill(
                        "triage-filter-recent",
                        "Last 7 days",
                        recent_on,
                        cx.listener(|this, _, _, cx| this.toggle_recent_only(cx)),
                    ))
                    .child(div().w(px(1.)).h(px(16.)).mx_1().bg(theme::surface1()))
                    .when(self.agents_resolved, |row| {
                        let can_cycle = self.available_agents.len() > 1;
                        row.child(
                            Button::new("triage-agent-select")
                                .ghost()
                                .small()
                                .icon(IconName::Bot)
                                .label(agent_label)
                                .disabled(!can_cycle)
                                .tooltip(if can_cycle {
                                    "Click to switch classification agent"
                                } else {
                                    "Agent used to classify PRs"
                                })
                                .on_click(cx.listener(|this, _, _, cx| this.cycle_agent(cx))),
                        )
                    })
                    .child({
                        let btn = Button::new("triage-setup-toggle")
                            .small()
                            .icon(IconName::Settings)
                            .label(if area_set { "Setup" } else { "Setup…" })
                            .debug_selector(|| "triage-setup-toggle".to_owned())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_setup(window, cx);
                            }));
                        if self.setup_open || !area_set { btn.outline() } else { btn.ghost() }
                    })
                    .child(
                        Button::new("triage-refresh")
                            .ghost()
                            .small()
                            .icon(IconName::RefreshCw)
                            .disabled(self.loading_list)
                            .tooltip("Refresh pull requests (⌘R)")
                            .debug_selector(|| "triage-refresh".to_owned())
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    )
                    .child(
                        Button::new("triage-open-pr-review")
                            .ghost()
                            .small()
                            .icon(IconName::GitPullRequest)
                            .label("PR Review")
                            .tooltip("Switch to full PR Review")
                            .debug_selector(|| "triage-open-pr-review".to_owned())
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(PrTriageEvent::OpenPrReview);
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_setup_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let draft_agent = self.draft_agent;
        let agent_choices: Vec<(Option<ReviewAgentKind>, &'static str)> = vec![
            (None, "Auto"),
            (Some(ReviewAgentKind::Claude), "Claude"),
            (Some(ReviewAgentKind::Codex), "Codex"),
            (Some(ReviewAgentKind::Antigravity), "Antigravity"),
            (Some(ReviewAgentKind::Vibe), "Mistral Vibe"),
        ];

        div()
            .id("triage-setup-panel")
            .debug_selector(|| "triage-setup-panel".to_owned())
            .w_full()
            .px_6()
            .py_4()
            .border_b_1()
            .border_color(theme::surface0())
            .bg(theme::surface0())
            .child(
                div()
                    .w_full()
                    .max_w(px(960.))
                    .mx_auto()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(theme::text())
                                            .child("PR Triage Setup"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(theme::subtext())
                                            .child("Describe what you own so Tempest can separate low-risk, contained PRs in your area from changes that need deeper human review."),
                                    ),
                            )
                            .child(
                                Button::new("triage-setup-close")
                                    .ghost()
                                    .small()
                                    .icon(IconName::X)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.setup_open = false;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(theme::text())
                                    .child("Area of responsibility"),
                            )
                            .child(
                                div()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(theme::surface1())
                                    .bg(theme::base())
                                    .p_2()
                                    .child(Textarea::new(&self.area_input).appearance(false).h(px(76.))),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(theme::text())
                                    .child("Additional review criteria (optional)"),
                            )
                            .child(
                                div()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(theme::surface1())
                                    .bg(theme::base())
                                    .p_2()
                                    .child(
                                        Textarea::new(&self.criteria_input)
                                            .appearance(false)
                                            .h(px(56.)),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_end()
                            .gap_4()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .w(px(150.))
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(theme::subtext())
                                            .child("Max logic lines (0 = off)"),
                                    )
                                    .child(
                                        div()
                                            .rounded_md()
                                            .border_1()
                                            .border_color(theme::surface1())
                                            .bg(theme::base())
                                            .px_2()
                                            .py_1()
                                            .child(Input::new(&self.max_lines_input).appearance(false)),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .w(px(150.))
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(theme::subtext())
                                            .child("Max files (0 = off)"),
                                    )
                                    .child(
                                        div()
                                            .rounded_md()
                                            .border_1()
                                            .border_color(theme::surface1())
                                            .bg(theme::base())
                                            .px_2()
                                            .py_1()
                                            .child(Input::new(&self.max_files_input).appearance(false)),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(theme::subtext())
                                            .child("Classification agent"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .children(agent_choices.into_iter().map(
                                                |(choice, label)| {
                                                    let selected = draft_agent == choice;
                                                    let id = SharedString::from(format!(
                                                        "triage-setup-agent-{label}"
                                                    ));
                                                    div()
                                                        .id(id)
                                                        .px_2()
                                                        .py_1()
                                                        .rounded_md()
                                                        .cursor_pointer()
                                                        .text_size(px(11.5))
                                                        .border_1()
                                                        .border_color(if selected {
                                                            theme::blue()
                                                        } else {
                                                            theme::surface1()
                                                        })
                                                        .bg(if selected {
                                                            theme::surface1()
                                                        } else {
                                                            theme::base()
                                                        })
                                                        .text_color(if selected {
                                                            theme::text()
                                                        } else {
                                                            theme::subtext()
                                                        })
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.draft_agent = choice;
                                                                cx.notify();
                                                            },
                                                        ))
                                                        .child(label)
                                                },
                                            )),
                                    ),
                            )
                            .child(div().flex_1())
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Button::new("triage-setup-cancel")
                                            .ghost()
                                            .small()
                                            .label("Cancel")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.setup_open = false;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("triage-setup-save")
                                            .primary()
                                            .small()
                                            .label("Save & Re-triage")
                                            .debug_selector(|| "triage-setup-save".to_owned())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.save_setup(cx);
                                            })),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_setup_prompt_banner(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("triage-setup-banner")
            .w_full()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(theme::blue().opacity(0.45))
            .bg(theme::blue().opacity(0.08))
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .min_w_0()
                    .child(Icon::new(IconName::Info).with_size(px(15.)).text_color(theme::blue()))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(theme::text())
                                    .child("Describe your area of responsibility in Setup"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(theme::subtext())
                                    .child("PR Triage is currently classifying by risk, data models/infra, and diff size. Add the areas you own so out-of-scope PRs are flagged for human review."),
                            ),
                    ),
            )
            .child(
                Button::new("triage-banner-configure")
                    .outline()
                    .small()
                    .label("Configure Setup")
                    .debug_selector(|| "triage-banner-configure".to_owned())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_setup(window, cx);
                    })),
            )
            .into_any_element()
    }

    fn render_no_agent_banner(&self) -> AnyElement {
        let message = if let Some(explicit) = self.triage_config.agent {
            format!(
                "Selected classification agent ({}) was not found on PATH. Choose another agent in Setup or configure its path in Settings → Programs.",
                explicit.display_name()
            )
        } else {
            "No headless agent CLI (Claude, Codex, Antigravity, or Mistral Vibe) was found on PATH. Install one or set its path in Settings → Programs to enable automatic triage classification.".to_owned()
        };
        div()
            .w_full()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(theme::yellow().opacity(0.45))
            .bg(theme::yellow().opacity(0.08))
            .flex()
            .items_center()
            .gap_2p5()
            .child(
                Icon::new(IconName::TriangleAlert).with_size(px(15.)).text_color(theme::yellow()),
            )
            .child(div().text_size(px(12.)).text_color(theme::text()).child(message))
            .into_any_element()
    }

    fn render_card(&self, entry: &TriageEntry, now: u64, cx: &mut Context<Self>) -> AnyElement {
        let pr = &entry.item.pr;
        let pr_ref = entry.key();
        let slug = entry.item.slug();
        let card_id =
            SharedString::from(format!("triage-card-{}-{}-{}", pr.owner, pr.repo, pr.number));
        let card_selector = card_id.to_string();
        let is_approved = entry.is_approved(self.viewer_login.as_deref());
        let is_draft = pr.is_draft;
        let is_closed = entry.is_closed_or_merged();

        let (badge_label, badge_color, border_accent) = if is_approved {
            ("Approved", theme::green(), theme::green().opacity(0.35))
        } else if entry.detail_state == Some(DetailState::Merged) {
            ("Merged", theme::overlay(), theme::surface1())
        } else if entry.detail_state == Some(DetailState::Closed) {
            ("Closed", theme::overlay(), theme::surface1())
        } else {
            match &entry.status {
                EntryStatus::Classified(v) => match v.classification {
                    TriageClassification::Straightforward => {
                        ("Straightforward", theme::green(), theme::green().opacity(0.45))
                    }
                    TriageClassification::NeedsHumanReview => {
                        ("Needs Human Review", theme::yellow(), theme::yellow().opacity(0.45))
                    }
                },
                EntryStatus::Queued => ("Queued", theme::overlay(), theme::surface1()),
                EntryStatus::Analyzing => ("Analyzing…", theme::blue(), theme::blue().opacity(0.4)),
                EntryStatus::Failed(_) => ("Unclassified", theme::red(), theme::red().opacity(0.4)),
            }
        };

        let is_straightforward = !is_closed
            && !is_draft
            && matches!(
                &entry.status,
                EntryStatus::Classified(v) if v.classification == TriageClassification::Straightforward
            );

        let updated = relative_age(&pr.updated_at, now);
        let waiting_pill = entry.meta.as_ref().and_then(|m| {
            let wait_ms = review::waiting_age_ms(
                m.waiting_since.as_deref(),
                &pr.created_at,
                pr.is_draft,
                now,
            )?;
            let tier = review::aging_tier(wait_ms);
            let color = match tier {
                AgingTier::Fresh => theme::subtext(),
                AgingTier::Aging => theme::yellow(),
                AgingTier::Stale => theme::red(),
            };
            Some((format!("waiting {}", review::format_waiting_duration(wait_ms)), color))
        });

        let checks_rollup = entry.meta.as_ref().and_then(|m| m.checks).or(match &entry.status {
            EntryStatus::Classified(v) => Some(v.facts.checks),
            _ => None,
        });
        let mergeable = entry
            .meta
            .as_ref()
            .map(|m| m.mergeable)
            .filter(|m| *m != Mergeable::Unknown)
            .unwrap_or(match &entry.status {
                EntryStatus::Classified(v) => v.facts.mergeable,
                _ => Mergeable::Unknown,
            });

        let pr_ref_title = pr_ref.clone();
        let pr_ref_review = pr_ref.clone();
        let pr_ref_approve = pr_ref.clone();
        let pr_ref_retry = pr_ref.clone();
        let pr_url = pr.url.clone();

        let approve_btn_id =
            SharedString::from(format!("triage-approve-{}-{}-{}", pr.owner, pr.repo, pr.number));
        let approve_selector = approve_btn_id.to_string();
        let review_btn_id =
            SharedString::from(format!("triage-review-{}-{}-{}", pr.owner, pr.repo, pr.number));
        let review_selector = review_btn_id.to_string();

        let mut card = div()
            .id(card_id)
            .debug_selector(move || card_selector)
            .w_full()
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(border_accent)
            .bg(theme::mantle())
            .flex()
            .flex_col()
            .gap_2p5();

        // Top row: badge + title + repo/author meta + status pills
        card = card.child(
            div()
                .flex()
                .items_start()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .min_w_0()
                        .flex_1()
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .child(status_pill(badge_label, badge_color))
                                .when(is_draft, |row| {
                                    row.child(status_pill("Draft", theme::overlay()))
                                })
                                .children(
                                    entry.item.sources.iter().map(|src| subtle_chip(src.label())),
                                )
                                .when_some(
                                    match &entry.status {
                                        EntryStatus::Classified(v)
                                            if v.overridden_to_human_review =>
                                        {
                                            Some("Safety guardrail")
                                        }
                                        _ => None,
                                    },
                                    |row, label| row.child(status_pill(label, theme::yellow())),
                                ),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("triage-title-{slug}")))
                                .cursor_pointer()
                                .text_size(px(14.))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(theme::text())
                                .hover(|s| s.text_color(theme::blue()))
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(PrTriageEvent::OpenInPrReview(pr_ref_title.clone()));
                                }))
                                .child(format!("{}  #{}", pr.title, pr.number)),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .text_size(px(11.5))
                                .text_color(theme::subtext())
                                .child(format!("{}/{}", pr.owner, pr.repo))
                                .child("·")
                                .child(format!("@{}", pr.author))
                                .when(!updated.is_empty(), |row| {
                                    row.child("·").child(format!("updated {updated}"))
                                })
                                .when_some(waiting_pill, |row, (label, color)| {
                                    row.child("·").child(div().text_color(color).child(label))
                                })
                                .when_some(
                                    match &entry.status {
                                        EntryStatus::Classified(v) => Some(&v.facts),
                                        _ => None,
                                    },
                                    |row, facts| {
                                        row.child("·")
                                            .child(
                                                div()
                                                    .text_color(theme::green())
                                                    .child(format!("+{}", facts.additions)),
                                            )
                                            .child(
                                                div()
                                                    .text_color(theme::red())
                                                    .child(format!("-{}", facts.deletions)),
                                            )
                                            .child(format!(
                                                "· {} {}",
                                                facts.files_changed,
                                                if facts.files_changed == 1 {
                                                    "file"
                                                } else {
                                                    "files"
                                                }
                                            ))
                                    },
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .flex_none()
                        .when_some(checks_rollup, |row, rollup| match rollup {
                            ChecksRollup::Passing => row.child(icon_status(
                                IconName::CircleCheck,
                                "Checks passing",
                                theme::green(),
                            )),
                            ChecksRollup::Failing => row.child(icon_status(
                                IconName::CircleX,
                                "Checks failing",
                                theme::red(),
                            )),
                            ChecksRollup::Pending => row.child(icon_status(
                                IconName::CircleDot,
                                "Checks running",
                                theme::yellow(),
                            )),
                            ChecksRollup::None => row,
                        })
                        .when(mergeable == Mergeable::Conflicting, |row| {
                            row.child(icon_status(
                                IconName::TriangleAlert,
                                "Conflicts",
                                theme::red(),
                            ))
                        }),
                ),
        );

        // Middle: classification summary & concrete reasons
        match &entry.status {
            EntryStatus::Classified(verdict) => {
                card = card.child(
                    div()
                        .text_size(px(12.5))
                        .text_color(theme::text())
                        .child(verdict.summary.clone()),
                );
                if !verdict.reasons.is_empty() {
                    card = card.child(div().flex().flex_wrap().gap_1p5().children(
                        verdict.reasons.iter().map(|reason| {
                            div()
                                .px_2()
                                .py_0p5()
                                .rounded_md()
                                .bg(theme::surface0())
                                .border_1()
                                .border_color(theme::surface1())
                                .text_size(px(11.))
                                .text_color(theme::subtext())
                                .child(reason.clone())
                        }),
                    ));
                }
            }
            EntryStatus::Queued => {
                let msg = if is_approved {
                    "Already approved on GitHub — click Re-triage to analyze if needed."
                } else if self.agents_resolved && self.effective_agent().is_none() {
                    "Waiting for a classification agent (none configured)."
                } else {
                    "Waiting in triage queue…"
                };
                card = card.child(div().text_size(px(12.)).text_color(theme::subtext()).child(msg));
            }
            EntryStatus::Analyzing => {
                let agent_name =
                    self.effective_agent().map(|a| a.display_name()).unwrap_or("agent");
                card = card.child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::blue())
                        .child(format!("Analyzing diff with {agent_name}…")),
                );
            }
            EntryStatus::Failed(err) => {
                card = card.child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::red())
                        .child(format!("Could not classify: {err}")),
                );
            }
        }

        // Bottom actions bar: Approve + Open in PR Review + Re-triage + Open on GitHub
        let mut actions = div().pt_1().flex().flex_wrap().items_center().gap_2();

        if !is_approved {
            let has_verified_head = matches!(
                &entry.status,
                EntryStatus::Classified(v) if review::is_commit_oid(&v.head_oid)
            );
            let approve_label = if entry.approving { "Approving…" } else { "Approve" };
            let mut approve_btn = Button::new(approve_btn_id)
                .small()
                .icon(IconName::Check)
                .label(approve_label)
                .disabled(entry.approving || is_draft || is_closed || !has_verified_head)
                .debug_selector(move || approve_selector)
                .tooltip(if is_closed {
                    "This pull request is no longer open"
                } else if is_draft {
                    "Draft pull requests cannot be approved"
                } else if !has_verified_head {
                    "Wait for triage classification to finish before approving here, or open in PR Review"
                } else {
                    "Approve this pull request on GitHub"
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.approve_pr(pr_ref_approve.clone(), cx);
                }));
            approve_btn =
                if is_straightforward { approve_btn.success() } else { approve_btn.outline() };
            actions = actions.child(approve_btn);
        } else {
            actions = actions.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(theme::green().opacity(0.14))
                    .text_size(px(11.5))
                    .text_color(theme::green())
                    .child(
                        Icon::new(IconName::CircleCheck)
                            .with_size(px(13.))
                            .text_color(theme::green()),
                    )
                    .child(if entry.approved_now {
                        "Approved just now"
                    } else {
                        "Already approved"
                    }),
            );
        }

        let mut review_btn = Button::new(review_btn_id)
            .small()
            .icon(IconName::ArrowRight)
            .label("Open in PR Review")
            .debug_selector(move || review_selector)
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(PrTriageEvent::OpenInPrReview(pr_ref_review.clone()));
            }));
        review_btn = if !is_straightforward && !is_approved {
            review_btn.primary()
        } else {
            review_btn.outline()
        };
        actions = actions.child(review_btn);

        actions = actions.child(div().flex_1());

        let is_analyzing = matches!(entry.status, EntryStatus::Analyzing);
        let retry_label =
            if matches!(entry.status, EntryStatus::Failed(_)) { Some("Retry") } else { None };
        let mut retriage_btn = Button::new(SharedString::from(format!("triage-retry-{slug}")))
            .ghost()
            .small()
            .icon(IconName::RefreshCw)
            .disabled(is_analyzing || self.effective_agent().is_none())
            .tooltip("Re-classify this pull request")
            .on_click(cx.listener(move |this, _, _, cx| {
                this.retriage_one(pr_ref_retry.clone(), cx);
            }));
        if let Some(label) = retry_label {
            retriage_btn = retriage_btn.label(label);
        }
        actions = actions.child(retriage_btn);

        actions = actions.child(
            Button::new(SharedString::from(format!("triage-github-{slug}")))
                .ghost()
                .small()
                .icon(IconName::ExternalLink)
                .tooltip("Open on GitHub (⌘-click for default browser)")
                .on_click(cx.listener(move |_, event, _, cx| {
                    if let Some(ev) = Self::open_url_event(&pr_url, event) {
                        cx.emit(ev);
                    }
                })),
        );

        card.child(actions).into_any_element()
    }

    fn render_section(
        &self,
        title: &'static str,
        subtitle: &'static str,
        dot_color: Hsla,
        entries: &[&TriageEntry],
        now: u64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_2p5()
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap_2()
                    .child(div().w(px(8.)).h(px(8.)).rounded_full().bg(dot_color))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .child(format!("{title} ({})", entries.len())),
                    )
                    .child(div().text_size(px(11.5)).text_color(theme::subtext()).child(subtitle)),
            )
            .children(entries.iter().map(|entry| self.render_card(entry, now, cx)))
            .into_any_element()
    }

    fn render_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let now = now_ms();
        let hide_drafts = self.triage_config.should_hide_drafts();
        let viewer = self.viewer_login.as_deref();

        let mut straightforward: Vec<&TriageEntry> = Vec::new();
        let mut needs_review: Vec<&TriageEntry> = Vec::new();
        let mut in_progress: Vec<&TriageEntry> = Vec::new();
        let mut failed: Vec<&TriageEntry> = Vec::new();
        let mut approved: Vec<&TriageEntry> = Vec::new();

        for entry in &self.entries {
            if hide_drafts && entry.item.pr.is_draft {
                continue;
            }
            if entry.is_approved(viewer) {
                approved.push(entry);
                continue;
            }
            if entry.is_closed_or_merged() {
                needs_review.push(entry);
                continue;
            }
            match &entry.status {
                EntryStatus::Classified(v) => match v.classification {
                    TriageClassification::Straightforward => straightforward.push(entry),
                    TriageClassification::NeedsHumanReview => needs_review.push(entry),
                },
                EntryStatus::Queued | EntryStatus::Analyzing => in_progress.push(entry),
                EntryStatus::Failed(_) => failed.push(entry),
            }
        }

        let visible_total = straightforward.len()
            + needs_review.len()
            + in_progress.len()
            + failed.len()
            + approved.len();

        let mut content =
            div().w_full().max_w(px(960.)).mx_auto().px_6().py_5().flex().flex_col().gap_5();

        if !self.triage_config.has_area_configured() && !self.setup_open {
            content = content.child(self.render_setup_prompt_banner(cx));
        }

        if self.agents_resolved && self.effective_agent().is_none() {
            content = content.child(self.render_no_agent_banner());
        }

        if let Some(error) = &self.list_error {
            content = content.child(
                div()
                    .w_full()
                    .p_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme::red().opacity(0.45))
                    .bg(theme::red().opacity(0.08))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::red())
                            .child(format!("Could not fetch pull requests: {error}")),
                    )
                    .child(
                        Button::new("triage-error-retry")
                            .outline()
                            .small()
                            .label("Retry")
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    ),
            );
        }

        if self.loading_list && self.entries.is_empty() {
            content = content.child(
                div()
                    .py_12()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(13.))
                    .text_color(theme::subtext())
                    .child("Fetching pull requests assigned to you…"),
            );
        } else if visible_total == 0 && self.list_error.is_none() {
            let hint = if !self.triage_config.should_include_team_reviews() {
                "Enable \"Team reviews\" above to also include pull requests requested from your teams."
            } else {
                "You are all caught up."
            };
            content = content.child(
                div()
                    .py_12()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::CircleCheck)
                            .with_size(px(28.))
                            .text_color(theme::green()),
                    )
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(theme::text())
                            .child("No pull requests waiting for triage"),
                    )
                    .child(div().text_size(px(12.)).text_color(theme::subtext()).child(hint)),
            );
        } else {
            if !straightforward.is_empty() {
                content = content.child(self.render_section(
                    "Straightforward",
                    "Low-risk, contained changes in your area that don't touch data models or infrastructure.",
                    theme::green(),
                    &straightforward,
                    now,
                    cx,
                ));
            }
            if !needs_review.is_empty() {
                content = content.child(self.render_section(
                    "Needs Human Review",
                    "Changes that need a human to review carefully and think through the implications.",
                    theme::yellow(),
                    &needs_review,
                    now,
                    cx,
                ));
            }
            if !in_progress.is_empty() {
                let (title, subtitle, color) = if self.effective_agent().is_some() {
                    ("Analyzing", "Classifying diffs in the background.", theme::blue())
                } else {
                    (
                        "Waiting for Classification",
                        "Install or configure an agent in Settings → Programs to classify these PRs.",
                        theme::overlay(),
                    )
                };
                content = content.child(self.render_section(
                    title,
                    subtitle,
                    color,
                    &in_progress,
                    now,
                    cx,
                ));
            }
            if !failed.is_empty() {
                content = content.child(self.render_section(
                    "Could Not Classify",
                    "Classification failed — retry or open in PR Review.",
                    theme::red(),
                    &failed,
                    now,
                    cx,
                ));
            }
            if !approved.is_empty() {
                let chevron =
                    if self.show_approved { IconName::ChevronDown } else { IconName::ChevronRight };
                let mut approved_block = div().w_full().flex().flex_col().gap_2p5().child(
                    div()
                        .id("triage-approved-toggle")
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_approved = !this.show_approved;
                            cx.notify();
                        }))
                        .child(Icon::new(chevron).with_size(px(14.)).text_color(theme::subtext()))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(theme::subtext())
                                .child(format!("Approved ({})", approved.len())),
                        ),
                );
                if self.show_approved {
                    approved_block = approved_block
                        .children(approved.iter().map(|entry| self.render_card(entry, now, cx)));
                }
                content = content.child(approved_block);
            }
        }

        div()
            .id("triage-scroll-body")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .child(content)
            .into_any_element()
    }
}

impl Render for PrTriageView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("pr-triage-view")
            .debug_selector(|| "pr-triage-view".to_owned())
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key_down))
            .size_full()
            .relative()
            .bg(theme::base())
            .text_color(theme::text())
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(self.render_header(cx))
            .when(self.setup_open, |col| col.child(self.render_setup_panel(cx)))
            .child(self.render_body(cx))
            .children(self.toast.clone().map(|(text, is_error)| {
                div()
                    .id("triage-toast")
                    .debug_selector(|| "triage-toast".to_owned())
                    .absolute()
                    .bottom_4()
                    .right_4()
                    .max_w(px(480.))
                    .p_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(if is_error { theme::red() } else { theme::surface1() })
                    .bg(theme::surface0())
                    .text_size(px(12.))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toast = None;
                        cx.notify();
                    }))
                    .child(text)
            }))
    }
}

fn count_badge(label: String, color: Hsla) -> gpui_kit::Div {
    div()
        .px_2()
        .py_0p5()
        .rounded_full()
        .bg(color.opacity(0.14))
        .text_size(px(11.))
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .text_color(color)
        .child(label)
}

fn status_pill(label: &str, color: Hsla) -> gpui_kit::Div {
    div()
        .px_2()
        .py_0p5()
        .rounded_full()
        .bg(color.opacity(0.15))
        .text_size(px(11.))
        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
        .text_color(color)
        .child(label.to_owned())
}

fn subtle_chip(label: &str) -> gpui_kit::Div {
    div()
        .px_1p5()
        .py_0p5()
        .rounded_md()
        .bg(theme::surface0())
        .text_size(px(10.5))
        .text_color(theme::subtext())
        .child(label.to_owned())
}

fn icon_status(icon: IconName, label: &str, color: Hsla) -> gpui_kit::Div {
    div()
        .flex()
        .items_center()
        .gap_1()
        .text_size(px(11.))
        .text_color(color)
        .child(Icon::new(icon).with_size(px(12.5)).text_color(color))
        .child(label.to_owned())
}

fn filter_pill(
    id: &'static str,
    label: &'static str,
    on: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .h(px(24.))
        .px_2()
        .flex()
        .items_center()
        .rounded_md()
        .cursor_pointer()
        .text_size(px(11.5))
        .when(on, |el| el.bg(theme::surface1()).text_color(theme::text()))
        .when(!on, |el| el.text_color(theme::subtext()))
        .hover(|el| el.bg(theme::surface0()).text_color(theme::text()))
        .on_click(on_click)
        .child(label)
}
