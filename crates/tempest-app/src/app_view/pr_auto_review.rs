//! Background PR Auto-Reviewer orchestration on [`AppCore`], global toolbar
//! toggle with in-progress confirmation dialog on [`AppView`], and the
//! Settings → PR Auto-Review page.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::setting::{
    NumberFieldOptions, SettingField, SettingGroup, SettingItem, SettingPage,
};
use gpui_kit::component::{Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{Context, Entity, PromptLevel, SharedString, WeakEntity, Window, div, px};
use tempest_core::change_review::CANCELLED_ERROR;
use tempest_core::config::PathResolver;
use tempest_core::pr::auto_review::{
    self, AutoReviewPrKey, AutoReviewPrMeta, AutoReviewPrRecord, AutoReviewRepoPolicy,
    AutoReviewRequestMode, AutoReviewRun, AutoReviewTrigger, DEFAULT_COOLDOWN_MINUTES,
    DEFAULT_MAX_AUTO_REVIEWS, Eligibility, PostedReviewRecord,
};
use tempest_core::pr::review::{self, Mergeable, ReviewEvent};
use tempest_core::secrets::{MacKeychain, SecretStore};
use tempest_core::time::now_ms;

use super::AppView;
use super::core::AppCore;
use crate::pr_review_view::{InProgressReviewInfo, PrAutoReviewSnapshot};
use crate::theme;

/// How often the background loop wakes up to check whether a poll is due.
const TICK: Duration = Duration::from_secs(10);
/// Minimum interval between automatic GitHub candidate polls.
const POLL_INTERVAL: Duration = Duration::from_secs(90);
/// Maximum number of automatically triggered PR reviews running concurrently.
const MAX_CONCURRENT_AUTO: usize = 1;

/// One active PR auto-review task in flight.
pub(super) struct InProgressRun {
    pub info: InProgressReviewInfo,
    pub cancel: Arc<AtomicBool>,
    pub seq: u64,
}

/// Process-wide PR Auto-Review state held by [`AppCore`].
#[derive(Default)]
pub(super) struct PrAutoReviewState {
    pub records: HashMap<AutoReviewPrKey, AutoReviewPrRecord>,
    pub records_loaded: bool,
    pub in_progress: HashMap<AutoReviewPrKey, InProgressRun>,
    pub next_run_seq: u64,
    pub eligibility: HashMap<AutoReviewPrKey, Eligibility>,
    pub last_errors: HashMap<AutoReviewPrKey, String>,
    pub posting: HashSet<AutoReviewPrKey>,
    /// Tracks `(head_oid, first_seen_at_ms)` when Tempest observes a PR head SHA
    /// change during this session so cooldown respects newly pushed commits.
    pub head_seen_at: HashMap<AutoReviewPrKey, (String, u64)>,
    pub last_poll: Option<Instant>,
    pub polling: bool,
    pub poll_due_now: bool,
}

/// Settings page input states for editing the block list and allow list.
pub(super) struct PrAutoReviewSettingsInputs {
    pub block_input: Entity<InputState>,
    pub allow_input: Entity<InputState>,
    pub error: Option<String>,
}

impl PrAutoReviewSettingsInputs {
    pub(super) fn new(window: &mut Window, cx: &mut Context<AppView>) -> Self {
        let block_input = cx.new(|cx| InputState::new(window, cx).placeholder("owner/repo"));
        let allow_input = cx.new(|cx| InputState::new(window, cx).placeholder("owner/repo"));
        cx.subscribe_in(&block_input, window, |this, _, event: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.add_auto_review_repo_entry(false, window, cx);
            }
        })
        .detach();
        cx.subscribe_in(&allow_input, window, |this, _, event: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.add_auto_review_repo_entry(true, window, cx);
            }
        })
        .detach();
        Self { block_input, allow_input, error: None }
    }
}

impl AppCore {
    /// Start loading saved PR auto-review records and, in live runs, start the
    /// background candidate polling loop.
    pub(super) fn start_pr_auto_review(&mut self, cx: &mut Context<Self>) {
        let paths = self.paths.clone();
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move { auto_review::load_all_records(&paths) })
                .await;
            let _ = this.update(cx, |this, cx| {
                // Merge loaded disk records without clobbering any runs created
                // in memory while startup load was in flight.
                for (key, record) in loaded {
                    this.pr_auto_review.records.entry(key).or_insert(record);
                }
                this.pr_auto_review.records_loaded = true;
                this.sync_pr_auto_review_to_views(cx);
                cx.notify();
            });
        })
        .detach();

        if !self.live {
            return;
        }
        let task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                if this.update(cx, |this, cx| this.poll_pr_auto_review_if_due(cx)).is_err() {
                    break;
                }
            }
        });
        self._tasks.push(task);
    }

    pub(super) fn in_progress_auto_review_count(&self) -> usize {
        self.pr_auto_review.in_progress.len()
    }

    /// Cancel every in-flight auto-review task (called on app quit or when user
    /// selects "Cancel In-Progress" after toggling auto-review off).
    pub(super) fn cancel_all_pr_auto_reviews(&mut self, cx: &mut Context<Self>) {
        let cancelled = !self.pr_auto_review.in_progress.is_empty();
        for (_, run) in self.pr_auto_review.in_progress.drain() {
            run.cancel.store(true, Ordering::SeqCst);
        }
        if cancelled {
            self.sync_pr_auto_review_to_views(cx);
            cx.notify();
        }
    }

    pub(super) fn pr_auto_review_snapshot(&self) -> PrAutoReviewSnapshot {
        PrAutoReviewSnapshot {
            config: self.config.pr_auto_review_config(),
            records: self.pr_auto_review.records.clone(),
            in_progress: self
                .pr_auto_review
                .in_progress
                .iter()
                .map(|(k, v)| (k.clone(), v.info.clone()))
                .collect(),
            eligibility: self.pr_auto_review.eligibility.clone(),
            last_errors: self.pr_auto_review.last_errors.clone(),
            posting: self.pr_auto_review.posting.clone(),
        }
    }

    /// Push the latest PR Auto-Review snapshot to every open PR Review view across
    /// all windows.
    pub(super) fn sync_pr_auto_review_to_views(&self, cx: &mut Context<Self>) {
        let snapshot = self.pr_auto_review_snapshot();
        let views: Vec<_> = self.windows.iter().map(|w| w.view.clone()).collect();
        cx.defer(move |cx| {
            for view in views {
                let review = view.upgrade().and_then(|v| v.read(cx).pr_review.clone());
                if let Some(review) = review {
                    let snap = snapshot.clone();
                    review.update(cx, |view, cx| view.set_auto_review_snapshot(snap, cx));
                }
            }
        });
    }

    /// Enable or disable PR Auto-Review globally (from the top toolbar or Settings).
    /// When disabled with `cancel_in_progress == true`, every running auto-review
    /// is cancelled immediately.
    pub(super) fn set_pr_auto_review_globally_enabled(
        &mut self,
        enabled: bool,
        cancel_in_progress: bool,
        cx: &mut Context<Self>,
    ) {
        self.change_config(
            move |config| {
                let mut auto = config.pr_auto_review_config();
                auto.globally_enabled = if enabled { None } else { Some(false) };
                config.pr_auto_review = auto.normalized();
            },
            cx,
        );
        if !enabled && cancel_in_progress {
            self.cancel_all_pr_auto_reviews(cx);
        }
        if enabled {
            self.pr_auto_review.poll_due_now = true;
        }
        self.sync_pr_auto_review_to_views(cx);
        cx.notify();
    }

    /// Poll GitHub for directly assigned / direct review-requested PRs and kick
    /// off eligible automatic reviews up to [`MAX_CONCURRENT_AUTO`].
    pub(super) fn poll_pr_auto_review_if_due(&mut self, cx: &mut Context<Self>) {
        if !self.pr_auto_review.records_loaded || self.pr_auto_review.polling {
            return;
        }
        let cfg = self.config.pr_auto_review_config();
        if !cfg.is_active() {
            return;
        }
        let due = self.pr_auto_review.poll_due_now
            || self.pr_auto_review.last_poll.is_none_or(|at| at.elapsed() >= POLL_INTERVAL);
        if !due {
            return;
        }
        self.pr_auto_review.polling = true;
        self.pr_auto_review.poll_due_now = false;
        self.pr_auto_review.last_poll = Some(Instant::now());

        let tools = self.pr_tools();
        cx.spawn(async move |this, cx| {
            let fetched = cx
                .background_executor()
                .spawn(async move {
                    let (candidates, viewer) =
                        auto_review::fetch_auto_review_candidates(&tools, &cfg)?;
                    let pr_refs: Vec<(String, String, u64)> = candidates
                        .iter()
                        .map(|p| (p.owner.clone(), p.repo.clone(), p.number))
                        .collect();
                    let mut metas = auto_review::fetch_auto_review_meta_batch(
                        &tools,
                        &pr_refs,
                        viewer.as_deref(),
                    );
                    // Wake GitHub's mergeability worker for any PR whose mergeability is Unknown.
                    for meta in metas.values_mut() {
                        if meta.mergeable == Mergeable::Unknown
                            && !meta.is_draft
                            && !meta.has_pending_checks
                        {
                            let probed = review::probe_rest_mergeable(
                                &tools,
                                &meta.owner,
                                &meta.repo,
                                meta.number,
                                Some(&meta.head_ref_oid),
                                Some(&meta.base_ref_name),
                            );
                            if probed != Mergeable::Unknown {
                                meta.mergeable = probed;
                            }
                        }
                    }
                    Ok::<_, String>((candidates, metas, viewer))
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                this.pr_auto_review.polling = false;
                let Ok((candidates, metas, viewer)) = fetched else {
                    return;
                };
                this.process_auto_review_poll(candidates, metas, viewer.as_deref(), cx);
            });
        })
        .detach();
    }

    pub(super) fn process_auto_review_poll(
        &mut self,
        candidates: Vec<review::ListedPr>,
        metas: HashMap<AutoReviewPrKey, AutoReviewPrMeta>,
        viewer_login: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let now = now_ms();
        let cfg = self.config.pr_auto_review_config();
        let mut eligible_queue: Vec<AutoReviewPrMeta> = Vec::new();

        for pr in candidates {
            let key = auto_review::pr_key(&pr.owner, &pr.repo, pr.number);
            let Some(meta) = metas.get(&key) else {
                continue;
            };
            // Track when we observed a head SHA change during this session so
            // cooldown waits after newly pushed commits even if local commit
            // author/committer dates are older.
            let observed_head_at_ms = match self.pr_auto_review.head_seen_at.get(&key) {
                Some((prev_oid, seen_at)) if prev_oid.eq_ignore_ascii_case(&meta.head_ref_oid) => {
                    Some(*seen_at)
                }
                Some(_) => {
                    self.pr_auto_review
                        .head_seen_at
                        .insert(key.clone(), (meta.head_ref_oid.clone(), now));
                    Some(now)
                }
                None => {
                    // First time seeing this PR in this session: record its head
                    // without artificially resetting cooldown on an already-old PR.
                    self.pr_auto_review
                        .head_seen_at
                        .insert(key.clone(), (meta.head_ref_oid.clone(), 0));
                    None
                }
            }
            .filter(|&ts| ts > 0);

            let record = self.pr_auto_review.records.get(&key);
            let is_running = self.pr_auto_review.in_progress.contains_key(&key);
            let eligibility = auto_review::evaluate_eligibility(
                &cfg,
                meta,
                record,
                is_running,
                observed_head_at_ms,
                viewer_login,
                now,
            );
            let is_eligible = eligibility == Eligibility::Eligible;
            self.pr_auto_review.eligibility.insert(key, eligibility);
            if is_eligible {
                eligible_queue.push(meta.clone());
            }
        }

        let active_auto = self
            .pr_auto_review
            .in_progress
            .values()
            .filter(|r| r.info.trigger == AutoReviewTrigger::Automatic)
            .count();
        let slots = MAX_CONCURRENT_AUTO.saturating_sub(active_auto);
        for meta in eligible_queue.into_iter().take(slots) {
            let key = auto_review::pr_key(&meta.owner, &meta.repo, meta.number);
            let mode = if self.pr_auto_review.records.get(&key).is_some_and(|r| !r.runs.is_empty())
            {
                AutoReviewRequestMode::Rereview
            } else {
                AutoReviewRequestMode::Fresh
            };
            self.start_pr_auto_review_run(
                meta.owner,
                meta.repo,
                meta.number,
                meta.title,
                AutoReviewTrigger::Automatic,
                mode,
                cx,
            );
        }

        self.sync_pr_auto_review_to_views(cx);
        cx.notify();
    }

    /// Launch one PR auto-review (automatic or manual fresh / re-review) off
    /// the main thread with live stage reporting and cancellation support.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_pr_auto_review_run(
        &mut self,
        owner: String,
        repo: String,
        number: u64,
        pr_title: String,
        trigger: AutoReviewTrigger,
        mode: AutoReviewRequestMode,
        cx: &mut Context<Self>,
    ) {
        let key = auto_review::pr_key(&owner, &repo, number);
        if self.pr_auto_review.in_progress.contains_key(&key) {
            return;
        }
        self.pr_auto_review.next_run_seq += 1;
        let seq = self.pr_auto_review.next_run_seq;
        let cancel = Arc::new(AtomicBool::new(false));
        let info = InProgressReviewInfo {
            pr_title,
            mode,
            trigger,
            started_at_ms: now_ms(),
            stage: "Starting".to_owned(),
        };
        self.pr_auto_review
            .in_progress
            .insert(key.clone(), InProgressRun { info, cancel: cancel.clone(), seq });
        self.pr_auto_review.last_errors.remove(&key);
        self.sync_pr_auto_review_to_views(cx);
        cx.notify();

        let previous_run =
            self.pr_auto_review.records.get(&key).and_then(|r| r.latest_run()).cloned();
        let next_run_number =
            self.pr_auto_review.records.get(&key).map_or(1, |r| r.run_count() as u32 + 1);
        let tools = self.pr_tools();
        let paths = self.paths.clone();
        let config = self.config.clone();
        let auto_config = self.config.pr_auto_review_config();
        let local_repos = self.local_repos();

        let (stage_tx, mut stage_rx) = futures::channel::mpsc::unbounded::<String>();
        let key_for_stage = key.clone();
        cx.spawn(async move |this, cx| {
            while let Some(stage) = stage_rx.next().await {
                let alive = this.update(cx, |this, cx| {
                    if let Some(entry) = this.pr_auto_review.in_progress.get_mut(&key_for_stage)
                        && entry.seq == seq
                    {
                        entry.info.stage = stage;
                        this.sync_pr_auto_review_to_views(cx);
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();

        let owner_bg = owner.clone();
        let repo_bg = repo.clone();
        let paths_bg = paths.clone();
        let cancel_bg = cancel.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let resolver = PathResolver::default();
                    let keychain = MacKeychain::from_env().ok();
                    let secrets = keychain.as_ref().map(|k| k as &dyn SecretStore);
                    let on_stage = |label: &str| {
                        let _ = stage_tx.unbounded_send(label.to_owned());
                    };
                    let run = auto_review::run_pr_auto_review(
                        &tools,
                        &paths_bg,
                        &config,
                        &resolver,
                        secrets,
                        &local_repos,
                        &owner_bg,
                        &repo_bg,
                        number,
                        trigger,
                        mode,
                        previous_run.as_ref(),
                        next_run_number,
                        &auto_config,
                        cancel_bg,
                        &on_stage,
                    )?;
                    Ok::<AutoReviewRun, String>(run)
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                let still_mine =
                    this.pr_auto_review.in_progress.get(&key).is_some_and(|r| r.seq == seq);
                if still_mine {
                    this.pr_auto_review.in_progress.remove(&key);
                }
                match result {
                    Ok(run) => {
                        if cancel.load(Ordering::Relaxed) {
                            this.sync_pr_auto_review_to_views(cx);
                            cx.notify();
                            return;
                        }
                        let record = this
                            .pr_auto_review
                            .records
                            .entry(key.clone())
                            .or_insert_with(|| AutoReviewPrRecord::new(&owner, &repo, number));
                        record.runs.push(run);
                        record.updated_at_ms = now_ms();
                        let to_save = record.clone();
                        this.pr_auto_review.last_errors.remove(&key);
                        this.save_auto_review_record(to_save, cx);
                        this.sync_pr_auto_review_to_views(cx);
                        cx.notify();
                    }
                    Err(err) => {
                        if err != CANCELLED_ERROR && !cancel.load(Ordering::Relaxed) {
                            this.pr_auto_review.last_errors.insert(key.clone(), err);
                        }
                        this.sync_pr_auto_review_to_views(cx);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn cancel_pr_auto_review_run(
        &mut self,
        owner: &str,
        repo: &str,
        number: u64,
        cx: &mut Context<Self>,
    ) {
        let key = auto_review::pr_key(owner, repo, number);
        if let Some(run) = self.pr_auto_review.in_progress.remove(&key) {
            run.cancel.store(true, Ordering::SeqCst);
            self.sync_pr_auto_review_to_views(cx);
            cx.notify();
        }
    }

    fn save_auto_review_record(&self, record: AutoReviewPrRecord, cx: &mut Context<Self>) {
        let paths = self.paths.clone();
        cx.background_executor()
            .spawn(async move {
                if let Err(err) = auto_review::save_record(&paths, &record) {
                    eprintln!("tempest: could not save PR auto-review record: {err}");
                }
            })
            .detach();
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn toggle_auto_review_finding(
        &mut self,
        owner: &str,
        repo: &str,
        number: u64,
        run_id: &str,
        finding_id: &str,
        selected: bool,
        cx: &mut Context<Self>,
    ) {
        let key = auto_review::pr_key(owner, repo, number);
        let Some(record) = self.pr_auto_review.records.get_mut(&key) else {
            return;
        };
        let Some(run) = record.run_by_id_mut(run_id) else {
            return;
        };
        let Some(comment) = run.draft_comments.iter_mut().find(|c| c.finding_id == finding_id)
        else {
            return;
        };
        if comment.posted {
            return;
        }
        comment.selected = selected;
        record.updated_at_ms = now_ms();
        let to_save = record.clone();
        self.save_auto_review_record(to_save, cx);
        self.sync_pr_auto_review_to_views(cx);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn select_auto_review_findings(
        &mut self,
        owner: &str,
        repo: &str,
        number: u64,
        run_id: &str,
        include_ask: bool,
        select: bool,
        cx: &mut Context<Self>,
    ) {
        let key = auto_review::pr_key(owner, repo, number);
        let Some(record) = self.pr_auto_review.records.get_mut(&key) else {
            return;
        };
        let Some(run) = record.run_by_id_mut(run_id) else {
            return;
        };
        for comment in &mut run.draft_comments {
            if comment.posted {
                continue;
            }
            if !select {
                comment.selected = false;
            } else if include_ask {
                comment.selected = true;
            } else {
                comment.selected = comment.tier == tempest_core::change_review::Tier::Fix;
            }
        }
        record.updated_at_ms = now_ms();
        let to_save = record.clone();
        self.save_auto_review_record(to_save, cx);
        self.sync_pr_auto_review_to_views(cx);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn update_auto_review_comment_body(
        &mut self,
        owner: &str,
        repo: &str,
        number: u64,
        run_id: &str,
        finding_id: &str,
        body: String,
        cx: &mut Context<Self>,
    ) {
        let key = auto_review::pr_key(owner, repo, number);
        let Some(record) = self.pr_auto_review.records.get_mut(&key) else {
            return;
        };
        let Some(run) = record.run_by_id_mut(run_id) else {
            return;
        };
        let Some(comment) = run.draft_comments.iter_mut().find(|c| c.finding_id == finding_id)
        else {
            return;
        };
        if comment.posted {
            return;
        }
        comment.body = body;
        record.updated_at_ms = now_ms();
        let to_save = record.clone();
        self.save_auto_review_record(to_save, cx);
        self.sync_pr_auto_review_to_views(cx);
    }

    /// Approve and post selected auto-review comments to GitHub in one batched review.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn post_auto_review_comments(
        &mut self,
        owner: String,
        repo: String,
        number: u64,
        run_id: String,
        event: ReviewEvent,
        summary_body: String,
        cx: &mut Context<Self>,
    ) {
        let key = auto_review::pr_key(&owner, &repo, number);
        if self.pr_auto_review.posting.contains(&key) {
            return;
        }
        let Some(run) = self
            .pr_auto_review
            .records
            .get(&key)
            .and_then(|r| r.runs.iter().find(|run| run.id == run_id))
            .cloned()
        else {
            return;
        };

        let payload = auto_review::build_post_payload(&run, &[], &summary_body);
        if event != ReviewEvent::Approve
            && payload.inline_comments.is_empty()
            && payload.body.trim().is_empty()
        {
            self.notify_pr_review_toast(
                "Select at least one comment or enter a review summary.".to_owned(),
                true,
                cx,
            );
            return;
        }

        self.pr_auto_review.posting.insert(key.clone());
        self.sync_pr_auto_review_to_views(cx);

        let tools = self.pr_tools();
        let head_oid = run.head_oid.clone();
        let owner_bg = owner.clone();
        let repo_bg = repo.clone();
        let payload_bg = payload.clone();
        cx.spawn(async move |this, cx| {
            let posted = cx
                .background_executor()
                .spawn(async move {
                    auto_review::submit_auto_review_comments(
                        &tools,
                        &owner_bg,
                        &repo_bg,
                        number,
                        &head_oid,
                        event,
                        &payload_bg,
                    )
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                this.pr_auto_review.posting.remove(&key);
                match posted {
                    Ok(()) => {
                        let event_label = match event {
                            ReviewEvent::Approve => "Approved",
                            ReviewEvent::RequestChanges => "Changes requested",
                            ReviewEvent::Comment => "Commented",
                        };
                        let posted_ids: HashSet<String> =
                            payload.finding_ids.iter().cloned().collect();
                        if let Some(record) = this.pr_auto_review.records.get_mut(&key)
                            && let Some(r) = record.run_by_id_mut(&run_id)
                        {
                            for c in &mut r.draft_comments {
                                if posted_ids.contains(&c.finding_id) {
                                    c.posted = true;
                                }
                            }
                            r.posted_reviews.push(PostedReviewRecord {
                                posted_at_ms: now_ms(),
                                event: event_label.to_owned(),
                                comment_count: payload.finding_ids.len(),
                                finding_ids: payload.finding_ids.clone(),
                            });
                            record.updated_at_ms = now_ms();
                            let to_save = record.clone();
                            this.save_auto_review_record(to_save, cx);
                        }
                        let msg = if payload.finding_ids.is_empty() {
                            event_label.to_owned()
                        } else {
                            format!(
                                "{event_label} with {} {}",
                                payload.finding_ids.len(),
                                if payload.finding_ids.len() == 1 { "comment" } else { "comments" }
                            )
                        };
                        this.sync_pr_auto_review_to_views(cx);
                        this.notify_pr_review_toast(msg, false, cx);
                        this.refresh_pr_views_after_auto_review_post(&owner, &repo, number, cx);
                    }
                    Err(err) => {
                        this.sync_pr_auto_review_to_views(cx);
                        this.notify_pr_review_toast(err, true, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn notify_pr_review_toast(&self, message: String, error: bool, cx: &mut Context<Self>) {
        let views: Vec<_> = self.windows.iter().map(|w| w.view.clone()).collect();
        cx.defer(move |cx| {
            for view in views {
                let review = view.upgrade().and_then(|v| v.read(cx).pr_review.clone());
                if let Some(review) = review {
                    let msg = message.clone();
                    review.update(cx, |v, cx| v.show_auto_review_toast(msg, error, cx));
                }
            }
        });
    }

    fn refresh_pr_views_after_auto_review_post(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
        cx: &mut Context<Self>,
    ) {
        let owner = owner.to_owned();
        let repo = repo.to_owned();
        let views: Vec<_> = self.windows.iter().map(|w| w.view.clone()).collect();
        cx.defer(move |cx| {
            for view in views {
                let review = view.upgrade().and_then(|v| v.read(cx).pr_review.clone());
                if let Some(review) = review {
                    let (o, r) = (owner.clone(), repo.clone());
                    review.update(cx, |v, cx| v.refresh_after_auto_review_post(&o, &r, number, cx));
                }
            }
        });
    }
}

impl AppView {
    /// Toggle PR Auto-Review globally from the top toolbar or command palette.
    /// If toggling off while reviews are in progress, raises a confirmation
    /// dialog asking whether to let existing reviews complete or cancel them.
    pub(super) fn toggle_pr_auto_review_global(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let currently_enabled =
            self.core.read(cx).config.pr_auto_review_config().is_globally_enabled();
        self.set_pr_auto_review_global_with_prompt(!currently_enabled, window, cx);
    }

    pub(super) fn set_pr_auto_review_global_with_prompt(
        &mut self,
        enable: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if enable {
            self.core.update(cx, |core, cx| {
                core.set_pr_auto_review_globally_enabled(true, false, cx);
            });
            return;
        }
        let in_progress = self.core.read(cx).in_progress_auto_review_count();
        if in_progress == 0 {
            self.core.update(cx, |core, cx| {
                core.set_pr_auto_review_globally_enabled(false, false, cx);
            });
            return;
        }
        let detail = if in_progress == 1 {
            "1 auto-review is currently in progress. Would you like to let it finish or cancel it now?"
                .to_owned()
        } else {
            format!(
                "{in_progress} auto-reviews are currently in progress. Would you like to let them finish or cancel them now?"
            )
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            "Disable PR Auto-Review?",
            Some(&detail),
            &["Let Finish", "Cancel In-Progress", "Keep Enabled"],
            cx,
        );
        let core = self.core.clone();
        cx.spawn(async move |_, cx| match answer.await {
            Ok(0) => {
                core.update(cx, |core, cx| {
                    core.set_pr_auto_review_globally_enabled(false, false, cx);
                });
            }
            Ok(1) => {
                core.update(cx, |core, cx| {
                    core.set_pr_auto_review_globally_enabled(false, true, cx);
                });
            }
            _ => {}
        })
        .detach();
    }

    pub(super) fn add_auto_review_repo_entry(
        &mut self,
        allow_list: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(inputs) = self.pr_auto_review_inputs.as_mut() else {
            return;
        };
        let input =
            if allow_list { inputs.allow_input.clone() } else { inputs.block_input.clone() };
        let raw = input.read(cx).value().trim().to_owned();
        if raw.is_empty() {
            return;
        }
        if review::repo_key(&raw).is_none() {
            inputs.error =
                Some(format!("'{raw}' is not a valid GitHub repository (use owner/repo)."));
            cx.notify();
            return;
        }
        inputs.error = None;
        input.update(cx, |state, cx| state.set_value("", window, cx));
        self.add_auto_review_repo_slug(allow_list, raw, cx);
    }

    pub(super) fn add_auto_review_repo_slug(
        &mut self,
        allow_list: bool,
        slug: String,
        cx: &mut Context<Self>,
    ) {
        self.change_config(
            move |config| {
                let mut auto = config.pr_auto_review_config();
                if allow_list {
                    auto.allow_list.push(slug);
                } else {
                    auto.block_list.push(slug);
                }
                config.pr_auto_review = auto.normalized();
            },
            cx,
        );
    }

    pub(super) fn remove_auto_review_repo_slug(
        &mut self,
        allow_list: bool,
        slug: String,
        cx: &mut Context<Self>,
    ) {
        self.change_config(
            move |config| {
                let mut auto = config.pr_auto_review_config();
                let list = if allow_list { &mut auto.allow_list } else { &mut auto.block_list };
                list.retain(|entry| !entry.eq_ignore_ascii_case(&slug));
                config.pr_auto_review = auto.normalized();
            },
            cx,
        );
    }
}

// --- Settings → PR Auto-Review Page ---

pub(super) fn pr_auto_review_page(view: &WeakEntity<AppView>, app: &AppCore) -> SettingPage {
    let cfg = app.config.pr_auto_review_config();
    let in_progress_count = app.in_progress_auto_review_count();
    let active_labels: Vec<String> = app
        .pr_auto_review
        .in_progress
        .iter()
        .map(|((o, r, n), run)| format!("{o}/{r}#{n} — {}", run.info.stage))
        .collect();

    let (reader_global, writer_global) = (view.clone(), view.clone());
    let global_switch = SettingField::switch(
        move |cx| {
            reader_global
                .upgrade()
                .map(|app| {
                    app.read(cx).core.read(cx).config.pr_auto_review_config().is_globally_enabled()
                })
                .unwrap_or(true)
        },
        move |on, cx| {
            let Some(app) = writer_global.upgrade() else {
                return;
            };
            // Route through the window prompt when turning off with reviews in progress.
            let window = app.read(cx).window_handle;
            let app_entity = app.clone();
            cx.defer(move |cx| {
                let _ = window.update(cx, |_, window, cx| {
                    app_entity.update(cx, |this, cx| {
                        this.set_pr_auto_review_global_with_prompt(on, window, cx);
                    });
                });
            });
        },
    );

    let (reader_policy, writer_policy) = (view.clone(), view.clone());
    let policy_dropdown = SettingField::dropdown(
        AutoReviewRepoPolicy::ALL
            .iter()
            .map(|p| (SharedString::from(p.key()), SharedString::from(p.label())))
            .collect(),
        move |cx| {
            reader_policy
                .upgrade()
                .map(|app| {
                    SharedString::from(
                        app.read(cx).core.read(cx).config.pr_auto_review_config().policy.key(),
                    )
                })
                .unwrap_or_else(|| SharedString::from(AutoReviewRepoPolicy::Off.key()))
        },
        move |key: SharedString, cx| {
            if let Some(app) = writer_policy.upgrade()
                && let Some(policy) = AutoReviewRepoPolicy::from_key(key.as_ref())
            {
                app.update(cx, |this, cx| {
                    this.change_config(
                        move |config| {
                            let mut auto = config.pr_auto_review_config();
                            auto.policy = policy;
                            config.pr_auto_review = auto.normalized();
                        },
                        cx,
                    );
                });
            }
        },
    );

    let cooldown_field = super::settings::number(
        view,
        NumberFieldOptions { min: 1.0, max: 1440.0, step: 1.0 },
        |config| f64::from(config.pr_auto_review_config().effective_cooldown_minutes()),
        |config, val| {
            let mut auto = config.pr_auto_review_config();
            auto.cooldown_minutes = Some((val.round() as u32).clamp(1, 1440));
            config.pr_auto_review = auto.normalized();
        },
    );

    let max_runs_field = super::settings::number(
        view,
        NumberFieldOptions { min: 1.0, max: 50.0, step: 1.0 },
        |config| f64::from(config.pr_auto_review_config().effective_max_auto_reviews()),
        |config, val| {
            let mut auto = config.pr_auto_review_config();
            auto.max_auto_reviews = Some((val.round() as u32).clamp(1, 50));
            config.pr_auto_review = auto.normalized();
        },
    );

    let global_group = SettingGroup::new()
        .title("Global control")
        .description(
            "Automatically run Tempest reviews on open pull requests assigned directly to you (not team review requests). Comments are always drafted for your approval before anything is posted to GitHub.",
        )
        .item(
            SettingItem::new("Enable PR Auto-Review globally", global_switch).description(
                "Mirrors the toolbar icon next to Notifications. When off, disables all automatic reviews regardless of the repository policy below.",
            ),
        )
        .item(SettingItem::render({
            let view = view.clone();
            move |_, _, _cx| {
                let (status_text, status_color) = if in_progress_count > 0 {
                    (
                        format!(
                            "{in_progress_count} {} in progress: {}",
                            if in_progress_count == 1 { "review" } else { "reviews" },
                            active_labels.join(", ")
                        ),
                        theme::green(),
                    )
                } else if !cfg.is_globally_enabled() {
                    ("Disabled globally from the toolbar.".to_owned(), theme::overlay())
                } else if cfg.policy == AutoReviewRepoPolicy::Off {
                    ("Turned off in repository policy.".to_owned(), theme::overlay())
                } else {
                    ("Active and watching pull requests assigned to you.".to_owned(), theme::blue())
                };
                let cancel_view = view.clone();
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .text_size(px(12.))
                            .text_color(status_color)
                            .child(Icon::new(IconName::Bot).with_size(px(13.)))
                            .child(status_text),
                    )
                    .when(in_progress_count > 0, |row| {
                        row.child(
                            Button::new("settings-auto-review-cancel-all")
                                .danger()
                                .xsmall()
                                .label("Cancel All")
                                .on_click(move |_, _, cx| {
                                    if let Some(app) = cancel_view.upgrade() {
                                        app.update(cx, |this, cx| {
                                            this.core.update(cx, |core, cx| {
                                                core.cancel_all_pr_auto_reviews(cx);
                                            });
                                        });
                                    }
                                }),
                        )
                    })
                    .into_any_element()
            }
        }));

    let repo_policy_group = SettingGroup::new()
        .title("Repository policy")
        .description("Choose which GitHub repositories are eligible for automatic reviews.")
        .item(
            SettingItem::new("Apply auto-reviews to", policy_dropdown).description(
                "All repositories except block list, only repositories on allow list, or turned off entirely.",
            ),
        )
        .item(render_repo_list_setting(
            view,
            false,
            "Block list",
            "Repositories excluded when applying to all repositories (owner/repo).",
        ))
        .item(render_repo_list_setting(
            view,
            true,
            "Allow list",
            "Repositories included when applying only to the allow list (owner/repo).",
        ));

    let guardrails_group = SettingGroup::new()
        .title("Timing & guardrails")
        .description(
            "Draft pull requests are always ignored automatically. Automatic reviews also wait until CI checks finish and skip pull requests with merge conflicts or changes requested by another human reviewer.",
        )
        .item(
            SettingItem::new("Cooldown period (minutes)", cooldown_field).description(format!(
                "Wait at least this many minutes after creation, readiness, or a push before automatically reviewing. Default: {DEFAULT_COOLDOWN_MINUTES} minutes."
            )),
        )
        .item(
            SettingItem::new("Automatic reviews per PR", max_runs_field).description(format!(
                "Maximum number of automatic reviews per pull request. Default: {DEFAULT_MAX_AUTO_REVIEWS}. You can always run a manual Fresh Review or Re-review from the Auto-Review tab."
            )),
        );

    SettingPage::new("PR Auto-Review")
        .icon(Icon::new(IconName::Bot))
        .description("Automatic Tempest reviews for pull requests assigned to you.")
        .group(global_group)
        .group(repo_policy_group)
        .group(guardrails_group)
}

fn render_repo_list_setting(
    view: &WeakEntity<AppView>,
    allow_list: bool,
    title: &'static str,
    description: &'static str,
) -> SettingItem {
    let view = view.clone();
    SettingItem::render(move |_, _, cx| {
        let Some(app) = view.upgrade() else {
            return div().into_any_element();
        };
        let (list, input_opt, error) = {
            let app_ref = app.read(cx);
            let cfg = app_ref.core.read(cx).config.pr_auto_review_config();
            let list = if allow_list { cfg.allow_list } else { cfg.block_list };
            let input_opt = app_ref
                .pr_auto_review_inputs
                .as_ref()
                .map(|i| if allow_list { i.allow_input.clone() } else { i.block_input.clone() });
            let error = app_ref.pr_auto_review_inputs.as_ref().and_then(|i| i.error.clone());
            (list, input_opt, error)
        };
        let kind = if allow_list { "allow" } else { "block" };
        let add_view = view.clone();

        let mut chips = div().flex().flex_wrap().items_center().gap_1p5();
        if list.is_empty() {
            chips = chips.child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme::overlay())
                    .child("No repositories listed."),
            );
        } else {
            for slug in &list {
                let rm_view = view.clone();
                let slug_rm = slug.clone();
                chips = chips.child(
                    div()
                        .px_2()
                        .py_0p5()
                        .rounded_md()
                        .bg(theme::surface0())
                        .border_1()
                        .border_color(theme::surface1())
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_size(px(11.5))
                        .text_color(theme::text())
                        .child(slug.clone())
                        .child(
                            div()
                                .id(SharedString::from(format!("auto-review-rm-{kind}-{slug}")))
                                .cursor_pointer()
                                .text_color(theme::overlay())
                                .hover(|s| s.text_color(theme::red()))
                                .on_click(move |_, _, cx| {
                                    if let Some(app) = rm_view.upgrade() {
                                        let slug_rm = slug_rm.clone();
                                        app.update(cx, |this, cx| {
                                            this.remove_auto_review_repo_slug(
                                                allow_list, slug_rm, cx,
                                            );
                                        });
                                    }
                                })
                                .child(Icon::new(IconName::X).with_size(px(11.))),
                        ),
                );
            }
        }

        let mut col = div().w_full().flex().flex_col().gap_1p5().child(
            div()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(div().text_size(px(13.)).text_color(theme::text()).child(title))
                .child(div().text_size(px(11.5)).text_color(theme::subtext()).child(description)),
        );
        if let Some(input) = input_opt {
            col = col.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .rounded_md()
                            .border_1()
                            .border_color(theme::surface1())
                            .child(Input::new(&input).appearance(false)),
                    )
                    .child(
                        Button::new(SharedString::from(format!("auto-review-add-{kind}")))
                            .debug_selector(move || format!("auto-review-add-{kind}"))
                            .small()
                            .outline()
                            .label("Add")
                            .on_click(move |_, window, cx| {
                                if let Some(app) = add_view.upgrade() {
                                    app.update(cx, |this, cx| {
                                        this.add_auto_review_repo_entry(allow_list, window, cx);
                                    });
                                }
                            }),
                    ),
            );
        }
        if let Some(err) = error {
            col = col.child(div().text_size(px(11.)).text_color(theme::red()).child(err));
        }
        col.child(chips).into_any_element()
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use gpui_kit::{Modifiers, MouseButton, TestAppContext, px};
    use tempest_core::change_review::{Severity, Tier};
    use tempest_core::pr::auto_review::{
        self, AutoReviewMode, AutoReviewPrRecord, AutoReviewRepoPolicy, AutoReviewRequestMode,
        AutoReviewRun, AutoReviewTrigger, DraftReviewComment, ExistingCommentRef,
        PrAutoReviewConfig,
    };
    use tempest_core::pr::review::{DiffSide, ReviewEvent};

    use super::InProgressRun;
    use crate::app_view::settings::page_index_for;
    use crate::app_view::test_support::{app_on_repo, eventually};
    use crate::pr_review_view::InProgressReviewInfo;

    fn make_stub_gh(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let gh = dir.join("gh");
        let log = dir.join("gh.log");
        let script = format!(
            r#"#!/bin/sh
printf '%s|' "$@" >> '{0}'
echo >> '{0}'
case "$1 $2" in
"search prs")
  case "$*" in
    *"user-review-requested:@me"*)
      echo '[{{"number":42,"title":"Add retry logic","url":"https://github.com/acme/web/pull/42","repository":{{"nameWithOwner":"acme/web"}},"author":{{"login":"alice"}},"isDraft":false,"createdAt":"2026-12-17T08:00:00Z","updatedAt":"2026-12-17T09:00:00Z"}}]'
      ;;
    *) echo '[]' ;;
  esac
  ;;
"api user") echo 'reviewer' ;;
"api graphql") echo '{{"data":{{}}}}' ;;
"api --method")
  body=$(cat)
  printf 'BODY:%s\n' "$body" >> '{0}'
  echo '{{}}'
  ;;
"pr review") exit 0 ;;
"pr view")
  echo '{{"number":42,"title":"Add retry logic","body":"Adds retries","url":"https://github.com/acme/web/pull/42","state":"OPEN","isDraft":false,"author":{{"login":"alice"}},"createdAt":"2026-12-17T08:00:00Z","updatedAt":"2026-12-17T09:00:00Z","headRefName":"retry-logic","baseRefName":"main","headRefOid":"1111111111111111111111111111111111111111","isCrossRepository":false,"additions":12,"deletions":2,"changedFiles":1,"mergeable":"MERGEABLE","mergeStateStatus":"CLEAN","reviewDecision":null,"reviewRequests":[],"latestReviews":[],"statusCheckRollup":[],"labels":[]}}'
  ;;
"pr diff")
  printf 'diff --git a/src/retry.rs b/src/retry.rs\n--- a/src/retry.rs\n+++ b/src/retry.rs\n@@ -1,1 +1,3 @@\n fn run() {{\n+    retry_forever();\n+    log_done();\n }}\n'
  ;;
esac
"#,
            log.display()
        );
        std::fs::write(&gh, script).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        (gh, log)
    }

    fn seed_auto_review_record() -> AutoReviewPrRecord {
        let mut rec = AutoReviewPrRecord::new("acme", "web", 42);
        rec.runs.push(AutoReviewRun {
            id: "cr-run-1".to_owned(),
            run_number: 1,
            trigger: AutoReviewTrigger::Automatic,
            mode: AutoReviewMode::Full,
            base_oid: "0000000000000000000000000000000000000000".to_owned(),
            head_oid: "1111111111111111111111111111111111111111".to_owned(),
            created_at_ms: 1000,
            duration_ms: 15_000,
            summary: "Found 1 bug to fix and 1 question to clarify.".to_owned(),
            draft_comments: vec![
                DraftReviewComment {
                    finding_id: "F1".to_owned(),
                    tier: Tier::Fix,
                    severity: Severity::Major,
                    title: "Unbounded retry loop".to_owned(),
                    file: "src/retry.rs".to_owned(),
                    line: 2,
                    commentable_side: Some(DiffSide::Right),
                    commentable_line: Some(2),
                    body: "As @bob pointed out earlier, `retry_forever()` has no max attempt cap and will hang callers.".to_owned(),
                    selected: true,
                    existing_reference: Some(ExistingCommentRef {
                        comment_id: "c-1".to_owned(),
                        author: "bob".to_owned(),
                        path: Some("src/retry.rs".to_owned()),
                        line: Some(2),
                        is_resolved: false,
                        excerpt: "Should we cap retries here?".to_owned(),
                    }),
                    carried: None,
                    check_quote: None,
                    check_source: None,
                    check_why: None,
                    posted: false,
                },
                DraftReviewComment {
                    finding_id: "F2".to_owned(),
                    tier: Tier::Ask,
                    severity: Severity::Major,
                    title: "Missing error log on abort".to_owned(),
                    file: "src/retry.rs".to_owned(),
                    line: 3,
                    commentable_side: Some(DiffSide::Right),
                    commentable_line: Some(3),
                    body: "Should `log_done()` also log when retries abort early?".to_owned(),
                    selected: false,
                    existing_reference: None,
                    carried: None,
                    check_quote: Some("silent abort is expected".to_owned()),
                    check_source: Some("src/retry.rs:3".to_owned()),
                    check_why: None,
                    posted: false,
                },
            ],
            fix_count: 1,
            ask_count: 1,
            follow_up_count: 0,
            withheld_count: 2,
            round: None,
            notes: Vec::new(),
            posted_reviews: Vec::new(),
            report: None,
        });
        rec
    }

    #[gpui_kit::test]
    fn title_bar_auto_review_toggle_sits_next_to_notifications_and_opens_settings(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());

        // Enable auto-review on all repos except block list.
        core.update(cx, |core, cx| {
            core.change_config(
                |c| {
                    c.pr_auto_review = PrAutoReviewConfig {
                        policy: AutoReviewRepoPolicy::AllExceptBlocked,
                        ..Default::default()
                    }
                    .normalized();
                },
                cx,
            );
        });
        cx.run_until_parked();

        let auto_bounds =
            cx.debug_bounds("title-pr-auto-review").expect("auto-review toggle is drawn");
        let notif_bounds =
            cx.debug_bounds("title-notifications").expect("notifications toggle is drawn");
        assert!(auto_bounds.origin.y < px(34.), "auto-review toggle sits in title bar");
        assert!(
            auto_bounds.right() <= notif_bounds.left() + px(2.),
            "auto-review toggle sits immediately left of notifications toggle"
        );

        // Left-click disables auto-review globally (overriding policy).
        assert!(core.read_with(cx, |core, _| core.config.pr_auto_review_config().is_active()));
        cx.simulate_click(auto_bounds.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(
            !core
                .read_with(cx, |core, _| core.config.pr_auto_review_config().is_globally_enabled())
        );
        assert!(!core.read_with(cx, |core, _| {
            core.config.pr_auto_review_config().allows_repo("acme", "web")
        }));

        // Second left-click re-enables globally.
        cx.simulate_click(auto_bounds.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(core.read_with(cx, |core, _| core.config.pr_auto_review_config().is_active()));

        // Right-click opens Settings → PR Auto-Review.
        let expected_page = page_index_for("pr-auto-review").expect("pr-auto-review settings page");
        cx.simulate_mouse_down(auto_bounds.center(), MouseButton::Right, Modifiers::default());
        cx.simulate_mouse_up(auto_bounds.center(), MouseButton::Right, Modifiers::default());
        cx.run_until_parked();
        assert!(view.read_with(cx, |app, _| app.settings_open));
        let settings_state =
            view.read_with(cx, |app, _| app.settings_state.clone().expect("settings state"));
        assert_eq!(
            settings_state.read_with(cx, |state, _| state.selected_index().page_ix),
            expected_page
        );
    }

    #[gpui_kit::test]
    fn disabling_auto_review_with_in_progress_prompts_let_finish_cancel_or_keep(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());

        let cancel_flag = Arc::new(AtomicBool::new(false));
        core.update(cx, |core, cx| {
            core.change_config(
                |c| {
                    c.pr_auto_review = PrAutoReviewConfig {
                        policy: AutoReviewRepoPolicy::AllExceptBlocked,
                        ..Default::default()
                    }
                    .normalized();
                },
                cx,
            );
            core.pr_auto_review.in_progress.insert(
                auto_review::pr_key("acme", "web", 42),
                InProgressRun {
                    info: InProgressReviewInfo {
                        pr_title: "Add retry logic".to_owned(),
                        mode: AutoReviewRequestMode::Fresh,
                        trigger: AutoReviewTrigger::Automatic,
                        started_at_ms: 1000,
                        stage: "Reviewing".to_owned(),
                    },
                    cancel: cancel_flag.clone(),
                    seq: 1,
                },
            );
            cx.notify();
        });
        cx.run_until_parked();

        let auto_bounds =
            cx.debug_bounds("title-pr-auto-review").expect("auto-review toggle is drawn");

        // 1) Choosing "Keep Enabled" keeps global enabled and does not cancel.
        cx.simulate_click(auto_bounds.center(), Modifiers::default());
        cx.simulate_prompt_answer("Keep Enabled");
        cx.run_until_parked();
        assert!(
            core.read_with(cx, |core, _| core.config.pr_auto_review_config().is_globally_enabled())
        );
        assert!(!cancel_flag.load(Ordering::SeqCst));
        assert_eq!(core.read_with(cx, |core, _| core.in_progress_auto_review_count()), 1);

        // 2) Choosing "Let Finish" disables globally while letting existing run finish.
        cx.simulate_click(auto_bounds.center(), Modifiers::default());
        cx.simulate_prompt_answer("Let Finish");
        cx.run_until_parked();
        assert!(
            !core
                .read_with(cx, |core, _| core.config.pr_auto_review_config().is_globally_enabled())
        );
        assert!(!cancel_flag.load(Ordering::SeqCst));
        assert_eq!(core.read_with(cx, |core, _| core.in_progress_auto_review_count()), 1);

        // 3) Re-enable, then choose "Cancel In-Progress": disables globally AND cancels run!
        cx.simulate_click(auto_bounds.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(
            core.read_with(cx, |core, _| core.config.pr_auto_review_config().is_globally_enabled())
        );

        cx.simulate_click(auto_bounds.center(), Modifiers::default());
        cx.simulate_prompt_answer("Cancel In-Progress");
        cx.run_until_parked();
        assert!(
            !core
                .read_with(cx, |core, _| core.config.pr_auto_review_config().is_globally_enabled())
        );
        assert!(cancel_flag.load(Ordering::SeqCst));
        assert_eq!(core.read_with(cx, |core, _| core.in_progress_auto_review_count()), 0);
    }

    #[gpui_kit::test]
    fn pr_review_auto_review_tab_shows_indicators_allows_selecting_ask_human_and_posts(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let (gh, log) = make_stub_gh(scratch._dir.path());
        let core = view.read_with(cx, |app, _| app.core.clone());

        core.update(cx, |core, cx| {
            core.change_config(|c| c.gh_path = Some(gh.to_string_lossy().into_owned()), cx);
            let rec = seed_auto_review_record();
            core.pr_auto_review.records.insert(rec.key(), rec);
            core.pr_auto_review.records_loaded = true;
            core.sync_pr_auto_review_to_views(cx);
        });

        // Open PR Review and wait for the stubbed PR #42 to appear in the sidebar.
        view.update_in(cx, |app, window, cx| {
            app.run_command("pr-dashboard", window, cx);
        });
        eventually(cx, "sidebar auto-review pill rendered", |cx| {
            cx.debug_bounds("review-pr-auto-acme/web#42").is_some()
        });

        // Select PR #42 in PR Review and open the Auto-Review tab.
        let pr_review = view.read_with(cx, |app, _| app.pr_review.clone().expect("pr_review"));
        pr_review.update(cx, |v, cx| {
            v.open_pr(("acme".to_owned(), "web".to_owned(), 42), cx);
        });
        eventually(cx, "auto-review tab button rendered", |cx| {
            cx.debug_bounds("review-page-auto-review").is_some()
        });

        let tab_bounds = cx.debug_bounds("review-page-auto-review").unwrap();
        cx.simulate_click(tab_bounds.center(), Modifiers::default());
        cx.run_until_parked();

        // Both manual Re-review and Fresh Review buttons are available since 1 run exists.
        assert!(cx.debug_bounds("auto-review-rereview").is_some());
        assert!(cx.debug_bounds("auto-review-fresh").is_some());

        // Initially Fix (F1) is selected, Ask Human (F2) is unselected.
        let key = auto_review::pr_key("acme", "web", 42);
        let initial_sel = core.read_with(cx, |core, _| {
            let run = core.pr_auto_review.records[&key].latest_run().unwrap();
            (run.draft_comments[0].selected, run.draft_comments[1].selected)
        });
        assert_eq!(initial_sel, (true, false));

        // Select Ask Human (F2) to include it in the posted review.
        core.update(cx, |core, cx| {
            core.toggle_auto_review_finding("acme", "web", 42, "cr-run-1", "F2", true, cx);
        });
        cx.run_until_parked();

        // Post as Comment -> sends both F1 (with @bob reference) and F2 to stubbed gh!
        core.update(cx, |core, cx| {
            core.post_auto_review_comments(
                "acme".to_owned(),
                "web".to_owned(),
                42,
                "cr-run-1".to_owned(),
                ReviewEvent::Comment,
                "Please take a look at these two points.".to_owned(),
                cx,
            );
        });
        eventually(cx, "both findings marked posted and sent to gh", |cx| {
            core.read_with(cx, |core, _| {
                let run = core.pr_auto_review.records[&key].latest_run().unwrap();
                run.draft_comments.iter().all(|c| c.posted) && run.posted_reviews.len() == 1
            })
        });

        let gh_log = std::fs::read_to_string(&log).unwrap();
        assert!(
            gh_log.contains("repos/acme/web/pulls/42/reviews"),
            "expected batched review POST: {gh_log}"
        );
        assert!(gh_log.contains("@bob"), "expected reference to @bob in posted body: {gh_log}");
        assert!(
            gh_log.contains("log_done()"),
            "expected selected Ask Human finding in posted body: {gh_log}"
        );
    }
}
