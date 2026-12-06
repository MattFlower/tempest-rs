//! Keeping up with pull requests: what each one in the Session panel's
//! list looks like now, and acting for the ones that are watched
//! (auto-fix, merge when ready, auto-archive).
//!
//! The pull requests the panel shows for the selected worktree are asked
//! about every [`SELECTED_EVERY`] while it is open; watched ones elsewhere
//! every [`WATCHED_EVERY`]. Those behind "Show more", and those known to be
//! merged or closed, are asked about once. Each ask runs `gh` on a
//! background thread, and so does every read and write of `pr-watch.json`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui_kit::{Context, Window};
use tempest_control::service::{Caller, Control};
use tempest_control::types::SendMessageParams;
use tempest_core::attention::Activity;
use tempest_core::pr::review::{self, Detail, DetailState};
use tempest_core::pr::watch::{self, Action, Delivery, Feedback, Watch, WatchStore};
use tempest_core::time::{iso8601, now_ms};

use super::AppView;
use super::core::AppCore;
use crate::session_panel::{PRS_SHOWN, WatchOption};

/// How often the loop looks at what is due.
const TICK: Duration = Duration::from_secs(5);
/// The selected worktree's pull requests, while the panel shows them.
const SELECTED_EVERY: Duration = Duration::from_secs(20);
/// Watched pull requests anywhere else, and any `gh` could not read.
const WATCHED_EVERY: Duration = Duration::from_secs(120);
/// Merges tried at one head before giving up on it.
const MERGE_TRIES: u32 = 3;

/// Per-option watch mutations queued while `pr-watch.json` is still loading so
/// toggling one option or recording a manual receipt never clobbers other saved
/// flags from disk.
#[derive(Clone, Debug)]
pub(super) enum PreloadWatchOp {
    SetOption {
        option: WatchOption,
        on: bool,
        agent: Option<String>,
        worktree: Option<String>,
        now_iso: String,
    },
    Dismiss,
    RecordManualCheckRuns(Vec<String>),
}

fn apply_preload_watch_op(watch: &mut Watch, op: &PreloadWatchOp) {
    match op {
        PreloadWatchOp::SetOption { option, on, agent, worktree, now_iso } => {
            match option {
                WatchOption::AutoFix => {
                    if *on {
                        watch.enable_auto_fix(agent.clone(), now_iso.clone());
                    } else {
                        watch.auto_fix = false;
                    }
                }
                WatchOption::MergeWhenReady => {
                    watch.merge_when_ready = *on;
                    watch.merge_tried = None;
                }
                WatchOption::AutoArchive => watch.auto_archive = *on,
            }
            if watch.worktree_path.is_none() {
                watch.worktree_path = worktree.clone();
            }
            if *on {
                watch.finished = false;
            }
        }
        PreloadWatchOp::Dismiss => {
            watch.dismissed = true;
            watch.auto_fix = false;
            watch.merge_when_ready = false;
            watch.auto_archive = false;
        }
        PreloadWatchOp::RecordManualCheckRuns(runs) => {
            watch.record_manual_check_runs(runs);
        }
    }
}

/// What is under way for pull requests, by address, so that a poll that
/// comes round again meanwhile does not start it twice.
#[derive(Default)]
pub(super) struct PrWork {
    /// Current auto-fix activation id per pull request, bumped whenever
    /// auto-fix is turned on/off or dismissed so an in-flight delivery from
    /// an earlier activation cannot block or record on the current one.
    fix_generation: HashMap<String, u64>,
    next_fix_generation: u64,
    /// Pull requests with a tell currently in flight, mapped to the
    /// auto-fix activation id that initiated it.
    telling: HashMap<String, u64>,
    archiving: HashSet<String>,
    /// The head a merge failed at, and how many times.
    merge_failures: HashMap<String, (String, u32)>,
    /// Why an archive was last put off, so that it is said once.
    archive_put_off: HashMap<String, String>,
    /// What auto-fix last said it could not do, so that it is said once.
    fix_trouble: HashMap<String, String>,
    /// `gh` could not read these at the last ask.
    unreadable: HashSet<String>,
    /// Pull requests with a poll currently in flight, mapped to the latest
    /// poll's sequence number. Periodic polls coalesce while an entry is
    /// present; superseding polls replace the sequence number so earlier
    /// in-flight responses (e.g. without feedback) are discarded.
    polling: HashMap<String, u64>,
    next_poll_seq: u64,
    /// `pr-watch.json` has been read: until then nothing is written.
    pub(super) loaded: bool,
    saving: bool,
    save_again: bool,
    /// Per-option mutations and manual check-send receipts queued before
    /// `pr-watch.json` finishes its initial load; replayed in order onto the
    /// loaded store so untouched saved flags are preserved.
    pub(super) pending_ops: Vec<(String, PreloadWatchOp)>,
    /// Active PR URLs whose watch option was turned on before `pr-watch.json`
    /// finished loading; polled only after disk receipts have been loaded and
    /// queued options replayed.
    pub(super) poll_after_load: HashSet<String>,
}

impl PrWork {
    fn is_polling(&self, url: &str) -> bool {
        self.polling.contains_key(url)
    }

    fn start_poll(&mut self, url: &str) -> u64 {
        self.next_poll_seq += 1;
        let seq = self.next_poll_seq;
        self.polling.insert(url.to_owned(), seq);
        seq
    }

    /// Finish a poll if it is still the latest one for `url`. Returns `false`
    /// when a newer superseding poll has invalidated it.
    fn finish_poll(&mut self, url: &str, seq: u64) -> bool {
        if self.polling.get(url) != Some(&seq) {
            return false;
        }
        self.polling.remove(url);
        true
    }

    fn current_fix_generation(&self, url: &str) -> u64 {
        self.fix_generation.get(url).copied().unwrap_or(0)
    }

    fn bump_fix_generation(&mut self, url: &str) -> u64 {
        self.next_fix_generation += 1;
        let generation = self.next_fix_generation;
        self.fix_generation.insert(url.to_owned(), generation);
        // Any in-flight tell belongs to the previous activation; clear it so
        // the new activation can deliver immediately.
        self.telling.remove(url);
        generation
    }

    /// Claim the in-flight tell slot for `url` under its current auto-fix
    /// activation. Returns `None` if a tell for the same activation is
    /// already in flight.
    fn start_tell(&mut self, url: &str) -> Option<u64> {
        let generation = self.current_fix_generation(url);
        if self.telling.get(url) == Some(&generation) {
            return None;
        }
        self.telling.insert(url.to_owned(), generation);
        Some(generation)
    }

    /// Complete an in-flight tell for `url`. Returns `true` only if `url` is
    /// still on the same auto-fix activation that initiated the send.
    fn finish_tell(&mut self, url: &str, generation: u64) -> bool {
        if self.telling.get(url) == Some(&generation) {
            self.telling.remove(url);
        }
        self.current_fix_generation(url) == generation
    }
}

/// The address a pull request is kept under, however it was written.
pub(super) fn pr_key(url: &str) -> String {
    review::canonical_pr_url(url).unwrap_or_else(|| url.to_owned())
}

/// Shared process-wide claim key in `AppCore::pr_checks_sending` for both
/// manual check sends and PR Auto-fix check tells.
pub(super) fn check_send_lock_key(pr_key: &str, run_key: &str) -> String {
    format!("{pr_key}\0{run_key}")
}

impl AppCore {
    pub(super) fn start_pr_watch(&mut self, cx: &mut Context<Self>) {
        let path = WatchStore::file(&self.paths);
        self.pr_watch = WatchStore::empty(path.clone());
        let task = cx.spawn(async move |this, cx| {
            let store = cx.background_executor().spawn(async move { WatchStore::load(path) }).await;
            let loaded = this.update(cx, |this, cx| {
                this.merge_loaded_pr_watch(store, cx);
                cx.notify();
            });
            if loaded.is_err() {
                return;
            }
            loop {
                cx.background_executor().timer(TICK).await;
                if this.update(cx, |this, cx| this.poll_prs(cx)).is_err() {
                    break;
                }
            }
        });
        self._tasks.push(task);
    }

    /// Merge `pr-watch.json` loaded from disk by replaying any per-option
    /// mutations and manual check-send receipts queued before disk load
    /// finished, so untouched saved flags are never overwritten.
    pub(super) fn merge_loaded_pr_watch(&mut self, mut store: WatchStore, cx: &mut Context<Self>) {
        let pending = std::mem::take(&mut self.pr_work.pending_ops);
        let had_pending = !pending.is_empty();
        for (url, op) in pending {
            apply_preload_watch_op(store.entry(&url), &op);
        }
        self.pr_watch = store;
        self.pr_work.loaded = true;
        if had_pending || std::mem::take(&mut self.pr_work.save_again) {
            self.save_pr_watch(cx);
        }
        let pending_polls: Vec<String> = self.pr_work.poll_after_load.drain().collect();
        for url in pending_polls {
            if self.pr_watch.prs.get(&url).is_some_and(Watch::is_active) {
                self.poll_pr(url, cx);
            }
        }
    }

    /// Record manual check-send receipts safely even before `pr-watch.json`
    /// finishes loading on startup.
    pub(super) fn record_manual_check_runs(
        &mut self,
        pr_key: &str,
        run_keys: &[String],
        cx: &mut Context<Self>,
    ) {
        if run_keys.is_empty() {
            return;
        }
        if !self.pr_work.loaded {
            self.pr_work.pending_ops.push((
                pr_key.to_owned(),
                PreloadWatchOp::RecordManualCheckRuns(run_keys.to_vec()),
            ));
            self.pr_work.save_again = true;
            return;
        }
        self.pr_watch.entry(pr_key).record_manual_check_runs(run_keys);
        self.save_pr_watch(cx);
    }

    /// Effective [`Watch`] for `pr_key`, including any pre-load queued ops.
    pub(super) fn effective_pr_watch(&self, pr_key: &str) -> Watch {
        let mut watch = self.pr_watch.get(pr_key);
        if !self.pr_work.loaded {
            for (url, op) in &self.pr_work.pending_ops {
                if url == pr_key {
                    apply_preload_watch_op(&mut watch, op);
                }
            }
        }
        watch
    }

    /// The pull requests the Session panel lists for every visible window
    /// that currently shows its panel: those shown, then those behind
    /// "Show more".
    fn visible_panel_prs(&self, cx: &gpui_kit::App) -> (Vec<String>, Vec<String>) {
        let mut shown = Vec::new();
        let mut rest = Vec::new();
        for record in &self.windows {
            let Some(view) = record.view.upgrade() else {
                continue;
            };
            let v = view.read(cx);
            if !v.session_panel_visible || v.is_window_covered() {
                continue;
            }
            let Some(path) = v.selected.as_deref() else {
                continue;
            };
            let known = self.session.as_ref().and_then(|session| session.pr_state(path));
            let mut urls: Vec<String> = Vec::new();
            let listed = self.panel_prs.get(path).into_iter().flatten();
            for url in known.map(|known| &known.pr_url).into_iter().chain(listed) {
                let url = pr_key(url);
                if !urls.contains(&url) && !self.pr_watch.get(&url).dismissed {
                    urls.push(url);
                }
            }
            let tail = urls.split_off(urls.len().min(PRS_SHOWN));
            for url in urls {
                if !shown.contains(&url) {
                    shown.push(url);
                }
            }
            for url in tail {
                if !shown.contains(&url) && !rest.contains(&url) {
                    rest.push(url);
                }
            }
        }
        (shown, rest)
    }

    fn poll_prs(&mut self, cx: &mut Context<Self>) {
        let (shown, rest) = self.visible_panel_prs(cx);
        let watched: Vec<String> = self
            .pr_watch
            .prs
            .iter()
            .filter(|(_, watch)| watch.is_active())
            .map(|(url, _)| url.clone())
            .collect();
        let mut due: Vec<String> = Vec::new();
        for url in shown.iter().chain(&rest).chain(&watched) {
            // Coalesce periodic polls while one is already in flight so a slow
            // fetch finishes instead of being repeatedly superseded.
            if due.contains(url) || self.pr_work.is_polling(url) {
                continue;
            }
            let on_show = shown.contains(url);
            let every = if self.pr_watch.prs.get(url).is_some_and(Watch::is_active) {
                Some(if on_show { SELECTED_EVERY } else { WATCHED_EVERY })
            } else if on_show && !self.pr_is_done(url) {
                Some(SELECTED_EVERY)
            } else {
                // Asked about once, for the panel to show.
                None
            };
            let every = every.map(|every| {
                if self.pr_work.unreadable.contains(url) { every.max(WATCHED_EVERY) } else { every }
            });
            let is_due = match (self.pr_statuses.get(url), every) {
                (None, _) => true,
                (Some((at, _)), Some(every)) => at.elapsed() >= every,
                (Some(_), None) => false,
            };
            if is_due {
                due.push(url.clone());
            }
        }
        for url in due {
            self.poll_pr(url, cx);
        }
    }

    /// Ask GitHub about one pull request now, and act on the answer.
    pub(super) fn poll_pr(&mut self, url: String, cx: &mut Context<Self>) {
        let Some((owner, repo, number)) = review::parse_pr_reference(&url) else {
            return;
        };
        // Marked as asked, so that the next tick does not ask again meanwhile.
        let known = self.pr_statuses.get(&url).and_then(|(_, detail)| detail.clone());
        self.pr_statuses.insert(url.clone(), (Instant::now(), known));
        let seq = self.pr_work.start_poll(&url);
        let with_feedback = self.pr_watch.get(&url).auto_fix;
        let viewer = self.pr_viewer.clone();
        let tools = self.pr_tools();
        cx.spawn(async move |this, cx| {
            let fetched = cx
                .background_executor()
                .spawn(async move {
                    // Who is signed in is asked once, not at every poll.
                    let viewer = viewer.or_else(|| review::viewer_login(&tools));
                    let fetched = watch::fetch(&tools, &owner, &repo, number, with_feedback);
                    (viewer, fetched)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let (viewer, fetched) = fetched;
                if viewer.is_some() {
                    this.pr_viewer = viewer;
                }
                if !this.pr_work.finish_poll(&url, seq) {
                    return;
                }
                // On a failure what was known stays shown, and it is asked
                // about less often.
                match fetched {
                    Ok((detail, feedback)) => {
                        this.pr_work.unreadable.remove(&url);
                        this.pr_statuses
                            .insert(url.clone(), (Instant::now(), Some(detail.clone())));
                        this.apply_pr_defaults(&url, &detail, cx);
                        this.act_on_pr(&url, &detail, feedback.as_ref(), cx);
                    }
                    Err(_) => {
                        this.pr_work.unreadable.insert(url.clone());
                        let known =
                            this.pr_statuses.get(&url).and_then(|(_, detail)| detail.clone());
                        this.pr_statuses.insert(url.clone(), (Instant::now(), known));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Watch a pull request seen for the first time as Settings → Agents
    /// → Pull requests says, if it is a new one of the user's own.
    pub(super) fn apply_pr_defaults(&mut self, url: &str, detail: &Detail, cx: &mut Context<Self>) {
        // Once chosen for, or dismissed, it is left as it is. A receipt-only
        // entry from a manual check send is NOT an explicit watch choice, so
        // defaults still apply while keeping the manual receipts.
        let existing_receipts = match self.pr_watch.prs.get(url) {
            Some(existing) if !existing.is_receipt_only() => return,
            Some(existing) => Some(existing.manually_sent_check_runs.clone()),
            None => None,
        };
        if !self.pr_work.loaded {
            return;
        }
        let Some(defaults) = self.config.pr_defaults.as_ref() else {
            return;
        };
        if !watch::takes_defaults(defaults, detail, self.pr_viewer.as_deref()) {
            return;
        }
        let worktree = self.pr_worktree_path(url);
        let agent = worktree.as_deref().and_then(|path| self.pr_agent_terminal(path));
        let mut watch = Watch::from_defaults(defaults, agent, worktree, iso8601(now_ms()));
        if let Some(receipts) = existing_receipts {
            watch.manually_sent_check_runs = receipts;
        }
        if watch.auto_fix {
            self.pr_work.bump_fix_generation(url);
        }
        self.pr_watch.prs.insert(url.to_owned(), watch);
        self.save_pr_watch(cx);
    }

    /// The open worktree a pull request is known to be from.
    fn pr_worktree_path(&self, url: &str) -> Option<String> {
        let session = self.session.as_ref();
        self.trees
            .keys()
            .find(|path| {
                session
                    .and_then(|session| session.pr_state(path))
                    .is_some_and(|known| pr_key(&known.pr_url) == url)
                    || self
                        .panel_prs
                        .get(*path)
                        .is_some_and(|urls| urls.iter().any(|listed| pr_key(listed) == url))
            })
            .cloned()
    }

    /// The agent auto-fix tells for a worktree's pull request: its first
    /// agent tab, in the worktree's own layout or in a window it was moved
    /// out into.
    fn pr_agent_terminal(&self, worktree_path: &str) -> Option<String> {
        let detached = self
            .windows
            .iter()
            .filter(|window| window.worktree.as_deref() == Some(worktree_path))
            .filter_map(|window| window.detached_tree.as_ref());
        self.trees
            .get(worktree_path)
            .into_iter()
            .chain(detached)
            .flat_map(|tree| tree.all_panes())
            .flat_map(|pane| &pane.tabs)
            .find(|tab| tab.kind.is_agent() && tab.terminal_id.is_some())
            .and_then(|tab| tab.terminal_id.clone())
    }

    pub(super) fn act_on_pr(
        &mut self,
        url: &str,
        detail: &Detail,
        feedback: Option<&Feedback>,
        cx: &mut Context<Self>,
    ) {
        if !self.pr_work.loaded {
            // Gate automated actions until `pr-watch.json` finishes loading and
            // replaying queued options so saved receipts are never missed and
            // automatic deliveries cannot be overwritten by the initial load.
            if self.pr_watch.prs.get(url).is_some_and(Watch::is_active) {
                self.pr_work.poll_after_load.insert(url.to_owned());
            }
            return;
        }
        if !self.pr_watch.prs.get(url).is_some_and(Watch::is_active) {
            return;
        }
        let viewer = self.pr_viewer.clone();
        let watch = self.pr_watch.entry(url);
        let before = watch.clone();
        let actions = watch::decide(watch, detail, feedback, viewer.as_deref(), now_ms());
        let watch = watch.clone();
        if watch != before {
            self.save_pr_watch(cx);
        }
        let mut tells = Vec::new();
        for action in actions {
            match action {
                Action::Tell { message, delivery } => tells.push((message, delivery)),
                Action::Merge { head_oid } => self.merge_when_ready(url, detail, head_oid, cx),
                Action::Archive { delete_branch } => {
                    if self.pr_work.archiving.insert(url.to_owned()) {
                        self.auto_archive(url, &watch, detail, delete_branch, cx)
                    }
                }
            }
        }
        // Defer any check-failure tell whose check runs are currently claimed by
        // an in-flight manual send (or another send) in `AppCore::pr_checks_sending`.
        let tells: Vec<(String, Delivery)> = tells
            .into_iter()
            .filter(|(_, delivery)| {
                !delivery
                    .check_runs
                    .iter()
                    .any(|rk| self.pr_checks_sending.contains(&check_send_lock_key(url, rk)))
            })
            .collect();
        // While a message for this auto-fix activation is on its way, the same
        // news is not sent again.
        if !tells.is_empty()
            && let Some(generation) = self.pr_work.start_tell(url)
        {
            let lock_keys: Vec<String> = tells
                .iter()
                .flat_map(|(_, d)| d.check_runs.iter())
                .map(|rk| check_send_lock_key(url, rk))
                .collect();
            for k in &lock_keys {
                self.pr_checks_sending.insert(k.clone());
            }
            self.tell_agent(url, &watch, generation, tells, lock_keys, cx);
        }
    }

    /// Write `pr-watch.json` on a background thread, one write at a time.
    pub(super) fn save_pr_watch(&mut self, cx: &mut Context<Self>) {
        // Not over the file before it has been read.
        if self.pr_work.saving || !self.pr_work.loaded {
            self.pr_work.save_again = true;
            return;
        }
        self.pr_work.saving = true;
        let store = self.pr_watch.clone();
        cx.spawn(async move |this, cx| {
            let saved = cx.background_executor().spawn(async move { store.save() }).await;
            if let Err(error) = saved {
                eprintln!("[tempest] could not save pr-watch.json: {error}");
            }
            let _ = this.update(cx, |this, cx| {
                this.pr_work.saving = false;
                // Something may have changed while that was being written.
                if std::mem::take(&mut this.pr_work.save_again) {
                    this.save_pr_watch(cx);
                }
            });
        })
        .detach();
    }

    /// Type messages into the agent auto-fix works with. What reached it
    /// is remembered; what did not is sent again at a later poll.
    fn tell_agent(
        &mut self,
        url: &str,
        watch: &Watch,
        generation: u64,
        tells: Vec<(String, Delivery)>,
        lock_keys: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let url = url.to_owned();
        let test_post = self.pick_post.clone();
        let trouble = match (&watch.agent_id, &self.host, &test_post) {
            (_, None, None) => {
                Some("Auto-fix cannot reach agents: Tempest is running without herdr-core.")
            }
            (None, _, _) => Some(
                "Auto-fix has news, but no agent tab was in front when it was turned on: turn it off and on with the agent's tab in front.",
            ),
            _ => None,
        };
        if let Some(trouble) = trouble {
            for k in &lock_keys {
                self.pr_checks_sending.remove(k);
            }
            self.pr_work.finish_tell(&url, generation);
            self.fix_trouble(&url, trouble.to_owned());
            return;
        }
        let Some(agent) = watch.agent_id.clone() else {
            for k in &lock_keys {
                self.pr_checks_sending.remove(k);
            }
            self.pr_work.finish_tell(&url, generation);
            return;
        };
        let host_client = self.host.as_ref().map(|h| h.client().clone());
        let paths = self.paths.clone();
        cx.spawn(async move |this, cx| {
            let (delivered, error) = cx
                .background_executor()
                .spawn(async move {
                    let mut delivered = Vec::new();
                    if let Some(post) = test_post {
                        for (message, delivery) in tells {
                            match post.post(&agent, &agent, &message, true) {
                                Ok(()) => delivered.push(delivery),
                                Err(error) => return (delivered, Some(error)),
                            }
                        }
                        return (delivered, None);
                    }
                    let Some(client) = host_client else {
                        return (
                            delivered,
                            Some("Tempest is running without herdr-core.".to_owned()),
                        );
                    };
                    let mut control = Control::new(client, paths, Caller::default());
                    for (message, delivery) in tells {
                        let sent = control.send(SendMessageParams {
                            target_id: agent.clone(),
                            message,
                            from_agent_id: None,
                            no_header: true,
                            raw: false,
                            now: false,
                            enter: None,
                            ..Default::default()
                        });
                        match sent {
                            Ok(_) => delivered.push(delivery),
                            Err(error) => return (delivered, Some(error.message)),
                        }
                    }
                    (delivered, None)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                // Record delivered receipts BEFORE releasing `pr_checks_sending`
                // so a concurrent manual send cannot slip in between release and
                // persistence.
                let active =
                    this.pr_work.finish_tell(&url, generation) && this.pr_watch.get(&url).auto_fix;
                if active && !delivered.is_empty() {
                    let watch = this.pr_watch.entry(&url);
                    for delivery in &delivered {
                        watch.delivered(delivery);
                    }
                    this.save_pr_watch(cx);
                }
                for k in &lock_keys {
                    this.pr_checks_sending.remove(k);
                }
                if !active {
                    cx.notify();
                    return;
                }
                match error {
                    Some(error) => this.fix_trouble(
                        &url,
                        format!("Auto-fix could not tell the agent (it will try again): {error}"),
                    ),
                    None => {
                        this.pr_work.fix_trouble.remove(&url);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Say what auto-fix could not do, once until it changes.
    fn fix_trouble(&mut self, url: &str, said: String) {
        if self.pr_work.fix_trouble.get(url) != Some(&said) {
            self.pr_work.fix_trouble.insert(url.to_owned(), said.clone());
            self.notice = Some(said);
        }
    }

    fn merge_when_ready(
        &mut self,
        url: &str,
        detail: &Detail,
        head_oid: String,
        cx: &mut Context<Self>,
    ) {
        let tools = self.pr_tools();
        let (owner, repo, number) = (detail.owner.clone(), detail.repo.clone(), detail.number);
        let url = url.to_owned();
        self.notice = Some(format!("Merging #{number}: its checks pass…"));
        cx.spawn(async move |this, cx| {
            let merged = {
                let head_oid = head_oid.clone();
                cx.background_executor()
                    .spawn(async move {
                        let method = watch::merge_method(&tools, &owner, &repo);
                        review::merge(&tools, &owner, &repo, number, method, &head_oid)
                    })
                    .await
            };
            let _ = this.update(cx, |this, cx| {
                match merged {
                    Ok(()) => {
                        this.pr_work.merge_failures.remove(&url);
                        this.notice = Some(format!("Merged #{number}."));
                    }
                    Err(error) => {
                        let failures = this.pr_work.merge_failures.entry(url.clone()).or_default();
                        if failures.0 != head_oid {
                            *failures = (head_oid.clone(), 0);
                        }
                        failures.1 += 1;
                        let again = failures.1 < MERGE_TRIES;
                        if again {
                            // Tried again at a later poll.
                            let watch = this.pr_watch.entry(&url);
                            if watch.merge_tried.as_deref() == Some(head_oid.as_str()) {
                                watch.merge_tried = None;
                            }
                            this.save_pr_watch(cx);
                        }
                        this.notice = Some(if again {
                            format!("Could not merge #{number} (it will try again): {error}")
                        } else {
                            format!(
                                "Could not merge #{number}, and gave up on this commit: {error}"
                            )
                        });
                    }
                }
                // Seen merged, or as it is now, at once.
                this.poll_pr(url, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Nothing more is to be done for a pull request.
    fn finish_pr(&mut self, url: &str, cx: &mut Context<Self>) {
        self.pr_watch.entry(url).finish();
        self.pr_work.archive_put_off.remove(url);
        self.save_pr_watch(cx);
    }

    /// Archive the worktree a merged or closed pull request came from,
    /// unless that would lose work or stop an agent in the middle of a
    /// turn. What may pass (a busy agent, unsaved work) is tried again at
    /// later polls; what cannot ends the watch.
    fn auto_archive(
        &mut self,
        url: &str,
        watch: &Watch,
        detail: &Detail,
        delete_branch: bool,
        cx: &mut Context<Self>,
    ) {
        let url = url.to_owned();
        let number = detail.number;
        let worktree = watch.worktree_path.as_ref().and_then(|path| {
            self.worktrees.values().flatten().find(|worktree| &worktree.path == path).cloned()
        });
        let (Some(worktree), Some(manager)) = (worktree, self.manager.clone()) else {
            self.pr_work.archiving.remove(&url);
            return self.finish_pr(&url, cx);
        };
        let path = worktree.path.clone();
        if worktree.path == worktree.repo_path {
            let why = "it is the repository's own folder";
            return self.never_archive(&url, number, &worktree.name, why, cx);
        }
        // Any one agent at work is enough to wait.
        let busy = self.hosted.values().filter(|hosted| hosted.worktree == path).any(|hosted| {
            matches!(hosted.activity(), Some(Activity::Working | Activity::NeedsInput))
        });
        if busy {
            return self.put_off_archive(
                &url,
                number,
                &worktree.name,
                "an agent in it is busy",
                cx,
            );
        }
        let tools = self.pr_tools();
        let vcs = self.worktree_vcs(&path);
        let head_oid = detail.head_ref_oid.clone();
        let head_branch = detail.head_ref_name.clone();
        cx.spawn(async move |this, cx| {
            let (blocker, current, deletable) = {
                let folder = PathBuf::from(&path);
                cx.background_executor()
                    .spawn(async move {
                        let blocker = watch::archive_blocker(&tools, &folder, vcs, &head_oid);
                        let manager = manager.lock();
                        let current = manager.worktree_vcs_info(&path).map(|(_, branch)| branch);
                        (blocker, current, manager.deletable_branch(&path))
                    })
                    .await
            };
            let _ = this.update(cx, |this, cx| {
                // Only the worktree whose branch the pull request is.
                let Some(current) = current else {
                    let why = "its branch could not be read";
                    return this.put_off_archive(&url, number, &worktree.name, why, cx);
                };
                if current != head_branch {
                    let why = "it is no longer on the pull request's branch";
                    return this.never_archive(&url, number, &worktree.name, why, cx);
                }
                if let Some(why) = blocker {
                    return this.put_off_archive(&url, number, &worktree.name, why, cx);
                }
                // The pull request's branch, and no other.
                let branch = deletable.filter(|branch| delete_branch && *branch == head_branch);
                this.pr_work.archiving.remove(&url);
                this.finish_pr(&url, cx);
                this.notice = Some(format!("#{number} is done: archiving {}.", worktree.name));
                this.archive_worktree_now(worktree, branch, None, cx);
            });
        })
        .detach();
    }

    /// Not archived, for a reason that will not pass: the watch ends.
    fn never_archive(
        &mut self,
        url: &str,
        number: u64,
        name: &str,
        why: &str,
        cx: &mut Context<Self>,
    ) {
        self.pr_work.archiving.remove(url);
        self.notice = Some(format!("#{number} is done; {name} was not archived: {why}."));
        self.finish_pr(url, cx);
    }

    /// Not archived yet, for a reason that may pass: said once.
    fn put_off_archive(
        &mut self,
        url: &str,
        number: u64,
        name: &str,
        why: &str,
        cx: &mut Context<Self>,
    ) {
        self.pr_work.archiving.remove(url);
        if self.pr_work.archive_put_off.get(url).map(String::as_str) != Some(why) {
            self.pr_work.archive_put_off.insert(url.to_owned(), why.to_owned());
            self.notice = Some(format!("#{number} is done; {name} will be archived later: {why}."));
            cx.notify();
        }
    }

    /// Whether a pull request is known to be merged or closed.
    pub(super) fn pr_is_done(&self, url: &str) -> bool {
        self.pr_statuses
            .get(&pr_key(url))
            .and_then(|(_, detail)| detail.as_ref())
            .is_some_and(|detail| matches!(detail.state, DetailState::Merged | DetailState::Closed))
    }
}

impl AppView {
    // --- What the panel's menus do ---

    pub(super) fn set_pr_watch_option(
        &mut self,
        url: &str,
        option: WatchOption,
        on: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let url = pr_key(url);
        // Who auto-fix tells, and which worktree is archived: the panel's.
        let agent = self.session_panel_agent_terminal(cx);
        let worktree = self.selected.clone();
        self.core.update(cx, |core, cx| {
            let op = PreloadWatchOp::SetOption {
                option,
                on,
                agent,
                worktree,
                now_iso: iso8601(now_ms()),
            };
            if option == WatchOption::AutoFix {
                core.pr_work.bump_fix_generation(&url);
                if on {
                    core.pr_work.fix_trouble.remove(&url);
                }
            }
            if on {
                core.pr_work.archive_put_off.remove(&url);
                core.pr_work.merge_failures.remove(&url);
            }
            if !core.pr_work.loaded {
                core.pr_work.pending_ops.push((url.clone(), op.clone()));
            }
            apply_preload_watch_op(core.pr_watch.entry(&url), &op);
            core.save_pr_watch(cx);
            if on {
                if core.pr_work.loaded {
                    core.poll_pr(url, cx);
                } else {
                    core.pr_work.poll_after_load.insert(url);
                }
            }
            cx.notify();
        });
    }

    pub(super) fn dismiss_pr(&mut self, url: &str, cx: &mut Context<Self>) {
        let url = pr_key(url);
        self.core.update(cx, |core, cx| {
            core.pr_work.bump_fix_generation(&url);
            let op = PreloadWatchOp::Dismiss;
            if !core.pr_work.loaded {
                core.pr_work.pending_ops.push((url.clone(), op.clone()));
            }
            apply_preload_watch_op(core.pr_watch.entry(&url), &op);
            core.save_pr_watch(cx);
            cx.notify();
        });
    }

    /// Convert to draft, or mark ready for review.
    pub(super) fn set_pr_draft(
        &mut self,
        url: &str,
        draft: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((owner, repo, number)) = review::parse_pr_reference(url) else {
            return;
        };
        let tools = self.core.read(cx).pr_tools();
        let url = url.to_owned();
        let core = self.core.clone();
        cx.spawn(async move |_this, cx| {
            let done = cx
                .background_executor()
                .spawn(async move {
                    if draft {
                        review::mark_draft(&tools, &owner, &repo, number)
                    } else {
                        review::mark_ready(&tools, &owner, &repo, number)
                    }
                })
                .await;
            core.update(cx, |core, cx| {
                core.notice = Some(match done {
                    Ok(()) if draft => format!("#{number} is a draft."),
                    Ok(()) => format!("#{number} is ready for review."),
                    Err(error) => error,
                });
                core.poll_pr(url, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Show a pull request's changes in PR Review.
    pub(super) fn view_pr_changes(
        &mut self,
        url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pr) = review::parse_pr_reference(url) else {
            return;
        };
        self.pending_review = Some(pr);
        self.set_pr_review_open(true, window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::PrWork;
    use crate::app_view::test_support::{app_on_repo, eventually};
    use gpui_kit::TestAppContext;
    use tempest_core::config::PrDefaultsConfig;
    use tempest_core::pr::review;

    fn pr(number: u64, author: &str, created_at: &str) -> review::Detail {
        let json = serde_json::json!({
            "number": number, "state": "OPEN", "author": { "login": author },
            "createdAt": created_at, "url": format!("https://github.com/o/r/pull/{number}"),
        });
        review::parse_detail(&json.to_string(), "o", "r").unwrap()
    }

    #[gpui_kit::test]
    fn a_new_pull_request_of_ones_own_is_watched_as_settings_say(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let (core, worktree) =
            view.read_with(cx, |app, _| (app.core.clone(), app.selected.clone()));
        let worktree = worktree.unwrap();
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });
        let url = |n: u64| format!("https://github.com/o/r/pull/{n}");
        core.update(cx, |app, _| {
            let path = worktree.clone();
            app.panel_prs.insert(path.clone(), (1..=4).map(url).collect());
            app.pr_viewer = Some("me".into());
            app.config.pr_defaults = Some(PrDefaultsConfig {
                auto_fix: Some(true),
                merge_when_ready: Some(true),
                auto_archive: None,
                since: Some("2026-12-04T10:00:00.000Z".into()),
            });
            // Already chosen for in the panel: left as it is.
            app.pr_watch.entry(&url(4)).auto_archive = true;
        });
        core.update(cx, |app, cx| {
            app.apply_pr_defaults(&url(1), &pr(1, "me", "2026-12-04T10:05:00Z"), cx);
            app.apply_pr_defaults(&url(2), &pr(2, "me", "2026-12-03T10:05:00Z"), cx);
            app.apply_pr_defaults(&url(3), &pr(3, "someone", "2026-12-04T10:05:00Z"), cx);
            app.apply_pr_defaults(&url(4), &pr(4, "me", "2026-12-04T10:05:00Z"), cx);
        });
        core.read_with(cx, |app, _| {
            let new = app.pr_watch.get(&url(1));
            assert!(new.auto_fix && new.merge_when_ready && !new.auto_archive);
            assert_eq!(new.worktree_path.as_deref(), Some(worktree.as_str()));
            assert!(!app.pr_watch.prs.contains_key(&url(2)), "opened before the defaults");
            assert!(!app.pr_watch.prs.contains_key(&url(3)), "someone else's");
            let chosen = app.pr_watch.get(&url(4));
            assert!(chosen.auto_archive && !chosen.auto_fix && !chosen.merge_when_ready);
        });
    }

    #[test]
    fn slow_polls_coalesce_while_superseding_polls_invalidate_older_ones() {
        let mut work = PrWork::default();
        let url = "https://github.com/o/r/pull/12";

        // Periodic poll starts: subsequent ticks see it in flight and coalesce.
        let slow = work.start_poll(url);
        assert!(work.is_polling(url));
        // When the slow poll eventually finishes, it is accepted and clears in-flight state.
        assert!(work.finish_poll(url, slow));
        assert!(!work.is_polling(url));

        // A background poll without feedback is superseded when auto-fix is enabled.
        let earlier = work.start_poll(url);
        let superseding = work.start_poll(url);
        assert!(work.is_polling(url));
        // Earlier response arriving first is discarded and keeps the newer poll active.
        assert!(!work.finish_poll(url, earlier));
        assert!(work.is_polling(url));
        // Superseding response is accepted.
        assert!(work.finish_poll(url, superseding));
        assert!(!work.is_polling(url));

        // Out-of-order completion: superseding finishes first, earlier arrives later.
        let earlier = work.start_poll(url);
        let superseding = work.start_poll(url);
        assert!(work.finish_poll(url, superseding));
        assert!(!work.is_polling(url));
        assert!(!work.finish_poll(url, earlier));
    }

    #[test]
    fn tells_are_scoped_to_the_auto_fix_activation_that_started_them() {
        let mut work = PrWork::default();
        let url = "https://github.com/o/r/pull/12";

        // Agent A starts a tell; a duplicate send in the same activation is suppressed.
        let gen_a = work.start_tell(url).unwrap();
        assert_eq!(work.start_tell(url), None);

        // User turns auto-fix off and back on for agent B while A's send is still in flight.
        work.bump_fix_generation(url);
        work.bump_fix_generation(url);

        // Agent B can start sending right away without being blocked by A's in-flight tell.
        let gen_b = work.start_tell(url).unwrap();
        assert_ne!(gen_a, gen_b);

        // A's late completion is ignored and does not clear B's in-flight slot.
        assert!(!work.finish_tell(url, gen_a));
        assert_eq!(work.start_tell(url), None);

        // B's completion is accepted and releases the slot.
        assert!(work.finish_tell(url, gen_b));
        assert!(work.start_tell(url).is_some());
    }
}
